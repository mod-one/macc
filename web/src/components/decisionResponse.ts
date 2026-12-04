import type {AnswerMode, ApprovalCondition, ArtifactRef, Decision, InterventionResponse} from '../api/decisions';

export interface DecisionDraft {
  instructionScope?: 'task' | 'project';
  responseMode?: AnswerMode;
  conditions?: ApprovalCondition[];
  artifacts?: ArtifactRef[];
  text: string;
  option: string;
  advisory: boolean;
  applyPatch?: boolean;
  supervisorProposalBinding?: string;
  fields?: Record<string, string>;
  outcome?: 'answer' | 'reject' | 'request_changes' | 'investigate';
  effects?: 'auto' | 'no_graph_change' | 'replan';
}

export const responseTypes: Record<InterventionResponse,string> = {
  custom:'Custom answer - supervisor handles the requested changes',
  completed:'Action completed — report the result',
  confirm_fact:'Confirm a fact (operator statement)',
  defer_observation:'Explicitly defer observation; keep it unverified',
  unable:'Required intervention is unavailable',
};
export const DEFER_VERIFICATION_TEXT = 'Use the current configuration. Defer the checks that cannot be performed, keep them as future verification obligations, produce a report and continue the implementation work that is possible. Do not mark deferred checks as passed.';
export function canReplaceNeutralResponse(current:Decision):boolean {
  return !!current.resolution && (current.status==='awaiting_supervisor'
    || current.status==='blocked_external' && current.request.kind==='intervention' && current.resolution.response_mode==='custom');
}
const objectValue=(value:unknown):value is Record<string,unknown>=>!!value && typeof value==='object' && !Array.isArray(value);
const nonemptyText=(value:unknown):value is string=>typeof value==='string' && !!value.trim();
const exactJson=(value:unknown):string=>JSON.stringify(value,(_,v:unknown)=>objectValue(v)?Object.fromEntries(Object.entries(v).sort(([a],[b])=>a.localeCompare(b))):v)??'null';
export function supervisorProposal(current:Decision) {
  const request=current.request;
  if(request.kind!=='decision' || !request.topic?.startsWith('supervisor-response:') || request.topic==='supervisor-response:') return null;
  const options=request.options.filter(o=>o.id==='apply');
  if(options.length!==1) return null;
  const option=options[0];
  // Native context is the complete proposal. Never silently drop a malformed
  // configuration effect and offer approval of just the accompanying patch.
  let context:unknown;
  try {context=JSON.parse(request.context);} catch {return null;}
  if(!objectValue(context) || !objectValue(context.source_decision) || !nonemptyText(context.source_decision.id)
    || typeof context.source_decision.version!=='number' || !Number.isSafeInteger(context.source_decision.version) || context.source_decision.version<1
    || !objectValue(context.original_response) || typeof context.original_response.text!=='string'
    || !objectValue(context.proposal)) return null;
  const proposal=context.proposal;
  if(!['context','replan'].includes(String(proposal.action)) || !nonemptyText(proposal.acknowledgement)
    || !nonemptyText(proposal.interpretation)
    || Object.keys(proposal).some(k=>!['action','acknowledgement','interpretation','patch','configuration','deferred_verifications','clarification'].includes(k))) return null;
  if(proposal.clarification!=null && typeof proposal.clarification!=='string') return null;
  if(proposal.deferred_verifications!==undefined && (!Array.isArray(proposal.deferred_verifications)
    || proposal.deferred_verifications.some(v=>!objectValue(v) || !nonemptyText(v.task_id) || !nonemptyText(v.source_task_id)
      || !Array.isArray(v.criteria) || !v.criteria.length || !v.criteria.every(nonemptyText)
      || Object.keys(v).some(k=>!['task_id','source_task_id','criteria'].includes(k)))
    || proposal.action!=='replan' && proposal.deferred_verifications.length>0)) return null;
  const patch=proposal.patch??null;
  const optionPatch=option.proposed_patch??(request.recommended_option_id==='apply'?request.proposed_patch:null)??null;
  if(exactJson(patch)!==exactJson(optionPatch)
    || patch!==null && (!objectValue(patch) || !Array.isArray(patch.operations))
    || proposal.action==='replan' && patch===null
    || proposal.action==='context' && patch!==null) return null;
  const configuration=proposal.configuration??null;
  if(configuration!==null && (!objectValue(configuration) || !nonemptyText(configuration.expected_revision)
    || !objectValue(configuration.changes) || !Object.keys(configuration.changes).length
    || Object.keys(configuration.changes).some(key=>!key.startsWith('/'))
    || Object.keys(configuration).some(key=>!['expected_revision','changes'].includes(key)))) return null;
  return {...option,proposed_patch:patch,configuration,proposal,originalText:context.original_response.text,
    binding:exactJson({id:current.id,version:current.version,request})};
}
export function supervisorProposalAccepted(current:Decision,draft:DecisionDraft):boolean {
  const proposal=supervisorProposal(current);
  return !!proposal && draft.responseMode==='structured' && draft.option==='apply'
    && draft.supervisorProposalBinding===proposal.binding && !!draft.applyPatch===(proposal.proposed_patch!==null)
    && !draft.advisory && (draft.effects??'auto')==='auto' && (draft.outcome??'answer')==='answer';
}
export function approveSupervisorProposal(current:Decision,draft:DecisionDraft):Partial<DecisionDraft>|null {
  const proposal=supervisorProposal(current);
  if(!proposal) return null;
  const fields={...draft.fields};
  delete fields.intervention_response; delete fields.performed; delete fields.result;
  return {responseMode:'structured',option:'apply',applyPatch:proposal.proposed_patch!==null,
    supervisorProposalBinding:proposal.binding,advisory:false,outcome:'answer',effects:'auto',fields};
}
export function answerMode(draft:DecisionDraft):AnswerMode {
  return draft.responseMode ?? (draft.option || draft.fields?.intervention_response && draft.fields.intervention_response!=='custom' ? 'structured' : 'custom');
}
export function customResponse(draft:DecisionDraft):Partial<DecisionDraft> {
  return {responseMode:'custom', option:'', fields:{}, conditions:[], applyPatch:false, supervisorProposalBinding:undefined, advisory:false, outcome:'answer', text:draft.text};
}
export function deferVerification(draft:DecisionDraft):Partial<DecisionDraft> {
  return {...customResponse(draft), effects:'replan', text:draft.text.length ? draft.text : DEFER_VERIFICATION_TEXT};
}
export function responseMode(current:Decision,draft:DecisionDraft):InterventionResponse {
  if(answerMode(draft)==='custom') return 'custom';
  return current.request.options.find(o=>o.id===draft.option)?.intervention_response
    ?? draft.fields?.intervention_response as InterventionResponse ?? 'custom';
}
export function responseFieldRequired(current:Decision,draft:DecisionDraft,id:string,required:boolean):boolean {
  if(answerMode(draft)==='custom' || !required || (draft.outcome??'answer')!=='answer') return false;
  if(current.request.kind!=='intervention') return true;
  const mode=responseMode(current,draft);
  return mode!=='defer_observation' && mode!=='unable' && !(mode==='confirm_fact' && ['performed','result'].includes(id));
}
export function changeResponseMode(current:Decision,draft:DecisionDraft,mode:InterventionResponse):Partial<DecisionDraft> {
  if(mode==='custom') return customResponse(draft);
  const fields:Record<string,string>={...draft.fields,intervention_response:mode};
  delete fields.performed; delete fields.result;
  const selected=current.request.options.find(o=>o.id===draft.option);
  return {responseMode:'structured', fields, option:selected?.intervention_response===mode?draft.option:'',
    outcome:mode==='unable'?'reject':'answer',applyPatch:false};
}

export function choiceText(current:Decision,draft:DecisionDraft):string {
  if(['intervention','approval','authorization'].includes(current.request.kind))return '';
  const values=(current.request.response_fields??[]).flatMap(field=>{const value=draft.fields?.[field.id];return value&&field.choices.includes(value)?[[field.label,value]]:[];});
  return values.length===1?values[0][1]:values.map(([label,value])=>`${label}: ${value}`).join('\n');
}
export function responseProblems(current: Decision, draft: DecisionDraft): Record<string, string> {
  const errors: Record<string, string> = {};
  if(answerMode(draft)==='custom') {
    if(!draft.text.trim()) errors.text='Write your response. Sending records your words, not a successful check or approval.';
    return errors;
  }
  const answering = (draft.outcome ?? 'answer') === 'answer';
  if(answering && draft.option==='apply' && current.request.topic?.startsWith('supervisor-response:')
    && !supervisorProposalAccepted(current,draft)) errors.text='Review the complete current proposal and explicitly accept it before sending. Your text is kept.';
  if (answering && current.request.kind === 'intervention') {
    if (responseMode(current,draft)==='completed' && draft.fields?.performed !== 'yes') errors.performed = 'Confirm that you performed the action, or choose “I cannot do this”.';
    if (responseMode(current,draft)==='completed' && !draft.fields?.result?.trim()) errors.result = 'Describe the actual result or paste the command output. A general note does not fill the requested result.';
    const mode=responseMode(current,draft);
    const declared=current.request.options.find(o=>o.id===draft.option)?.intervention_response;
    if(declared && draft.fields?.intervention_response && declared!==draft.fields.intervention_response) errors.intervention_response='Refresh the response type: it contradicts the selected option.';
    if(mode!=='completed' && draft.fields?.performed==='yes') errors.performed='A confirmation or deferral cannot claim a physical action.';
    if(mode==='unable') errors.intervention_response='Choose the rejection outcome for inability to help.';
    if (draft.advisory) errors.advisory = 'An intervention result must be explicit; turn off advisory guidance.';
  }
  for (const field of current.request.response_fields ?? []) {
    const value = draft.fields?.[field.id] ?? '';
    if (responseFieldRequired(current,draft,field.id,field.required) && !value.trim()) errors[field.id] = `Please complete: ${field.label}.`;
    else if (value && field.choices.length && !field.choices.includes(value)) errors[field.id] = `Choose one of the listed values for ${field.label}.`;
  }
  if (answering && ['approval', 'authorization'].includes(current.request.kind) && !draft.fields?.evidence?.trim()) errors.evidence = 'Provide the evidence for this approval.';
  if (!draft.text.trim() && !draft.option && !choiceText(current,draft) && !(current.request.kind === 'intervention' && (responseMode(current,draft)==='completed' && draft.fields?.result?.trim() || ['confirm_fact','defer_observation','unable'].includes(responseMode(current,draft))))) errors.text = 'Write an answer or choose an option.';
  return errors;
}

export function decisionAnswer(current: Decision, draft: DecisionDraft) {
  if(answerMode(draft)==='custom') return {
    action:'answer', id:current.id, version:current.version, response_mode:'custom',
    ...(draft.instructionScope==='project'?{instruction_scope:'project' as const}:{}),
    text:draft.text, option:null, advisory:false, apply_patch:false,
    effects:draft.effects??'auto', conditions:[], artifacts:draft.artifacts??[], fields:{}, outcome:'answer',
  };
  if((draft.outcome??'answer')==='answer' && draft.option==='apply' && current.request.topic?.startsWith('supervisor-response:')
    && !supervisorProposalAccepted(current,draft)) throw new Error('Review and explicitly approve the exact current supervisor proposal before sending.');
  return {
    action: 'answer', id: current.id, version: current.version, response_mode:'structured',
    text: draft.text.trim() ? draft.text : current.request.kind === 'intervention' && responseMode(current,draft)!=='custom' ? draft.fields?.result || responseTypes[responseMode(current,draft)] : current.request.options.find(o => o.id === draft.option)?.label ?? choiceText(current,draft),
    option: draft.option || null, advisory: draft.advisory, apply_patch: !!draft.applyPatch,
    effects: draft.effects ?? 'auto', conditions: draft.conditions ?? [], artifacts: draft.artifacts ?? [],
    fields: draft.fields ?? {}, outcome: draft.outcome ?? 'answer',
  };
}
