import { MemoryRouter } from 'react-router-dom';
import Inbox from '../pages/ops/Inbox';
import {act,fireEvent,render,screen,waitFor} from '@testing-library/react';
import {beforeEach,expect,it,vi} from 'vitest';
import {DecisionCenter} from './DecisionCenter';
import type {Decision,DecisionSnapshot} from '../api/decisions';
const api=vi.hoisted(()=>({get:vi.fn(),mutate:vi.fn()}));
vi.mock('../api/decisions',()=>({getDecisions:api.get,mutateDecisions:api.mutate,getTaskDecisionContexts:vi.fn().mockResolvedValue([])}));
const decision:Decision={id:'question-1',version:1,status:'pending_human',effective_risk:'high',request:{task_id:'A',kind:'decision',question:'Quel contrat public conserver ?',context:'Deux clients consomment le contrat.',recommendation:'Conserver SQLite.',recommended_option_id:'sqlite',options:[{id:'sqlite',label:'Conserver SQLite',consequences:['Contrat conservé']}],affected_tasks:['A','B']},resolution:null};
function structured(completed=false) {
  fireEvent.click(screen.getByText('More options: structured responses'));
  fireEvent.click(screen.getByRole('button',{name:'Use structured fields'}));
  if(completed) fireEvent.change(screen.getByLabelText(/Intervention response type/),{target:{value:'completed'}});
}
function snapshot(mode:'high'|'never_ask'='high'):DecisionSnapshot{return{enabled:true,policy:{enabled:true,human_question_min_risk:mode,max_context_bytes:32768,max_request_bytes:65536,trust_mode:'local_trust',mandatory_human_triggers:[]},decisions:[structuredClone(decision)],events:[],plan:{id:'plan',graph_version:1,decision_epoch:1}};}
it('restores a secured instruction as an editable draft, never as an approved answer',async()=>{
 const data=snapshot();data.policy.trust_mode='secure_approval';data.approval_broker_available=false;
 const exact='  Use the current configuration.\nKeep verification pending.  ';
 data.decisions[0].request.response_draft=exact;api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');
 expect(screen.getByLabelText('Your response')).toHaveValue(exact);expect(api.mutate).not.toHaveBeenCalled();
 fireEvent.click(screen.getByRole('button',{name:'Prepare approver challenge'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'answer',challenge:true,response_mode:'custom',text:exact,option:null,apply_patch:false})));
});
beforeEach(()=>{sessionStorage.clear();api.get.mockReset();api.mutate.mockReset();api.get.mockResolvedValue(snapshot());api.mutate.mockResolvedValue({});});
it('binds explicitly chosen project scope into the independent approval challenge',async()=>{
 const data=snapshot();data.policy.trust_mode='secure_approval';data.approval_broker_available=false;api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');
 expect(screen.getByLabelText('Instruction scope')).toHaveValue('task');
 fireEvent.change(screen.getByLabelText('Your response'),{target:{value:'  Keep my words exactly.  '}});
 fireEvent.change(screen.getByLabelText(/Instruction scope/),{target:{value:'project'}});
 fireEvent.click(screen.getByRole('button',{name:'Prepare approver challenge'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'answer',challenge:true,instruction_scope:'project',text:'  Keep my words exactly.  '})));
});
it.each(['awaiting_supervisor','blocked_external'])('replaces a neutral %s response only after reopening and sending explicitly',async status=>{
 const data=snapshot();const current=data.decisions[0];current.version=2;current.status=status;current.request.kind='intervention';
 current.resolution={response_mode:'custom',effects:'no_graph_change',answered_version:1,text:'Use the current setup.\nKeep verification pending.',selected_option_id:null,actor:'operator',origin:'human_local_trust',recorded_at:'2026-12-02T10:00:00Z',advisory:false};
 api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('button',{name:'Decisions, 0 pending'});
 expect(screen.queryByRole('dialog')).not.toBeInTheDocument();fireEvent.click(screen.getByRole('button',{name:'Decisions, 0 pending'}));
 expect(screen.queryByRole('button',{name:'Send answer'})).not.toBeInTheDocument();fireEvent.click(screen.getByRole('button',{name:'Replace recorded response'}));
 expect(screen.getByLabelText('Your response')).toHaveValue(current.resolution.text);expect(api.mutate).not.toHaveBeenCalled();
 const text='Revised instruction, with checks still pending.';fireEvent.change(screen.getByLabelText('Your response'),{target:{value:text}});
 fireEvent.click(screen.getByRole('button',{name:'Decide later'}));fireEvent.click(screen.getByRole('button',{name:'Decisions, 0 pending'}));
 fireEvent.click(screen.getByRole('button',{name:'Replace recorded response'}));expect(screen.getByLabelText('Your response')).toHaveValue(text);
 expect(screen.getByText('Use the current setup. Keep verification pending.')).toBeInTheDocument();
 const next=structuredClone(data);next.decisions[0].version=3;next.decisions[0].status='awaiting_supervisor';next.decisions[0].resolution={...current.resolution,answered_version:2,text};
 api.get.mockResolvedValue(next);api.mutate.mockResolvedValue(next.decisions[0]);fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 await waitFor(()=>expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
 expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'answer',version:2,response_mode:'custom',text,effects:'no_graph_change',option:null,apply_patch:false}));
});
it('shows options and saves exact human conditions only after explicit send',async()=>{
    render(<DecisionCenter/>);expect(await screen.findByRole('dialog')).toBeInTheDocument();
    const answer=screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/);fireEvent.change(answer,{target:{value:'Garder SQLite.\nNe pas modifier le contrat.'}});expect(api.mutate).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'answer',version:1,text:'Garder SQLite.\nNe pas modifier le contrat.',option:null,apply_patch:false})));
});
it('deferring preserves the draft and never submits',async()=>{
    render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Brouillon à conserver'}});fireEvent.click(screen.getByRole('button',{name:'Decide later'}));expect(screen.queryByRole('dialog')).not.toBeInTheDocument();expect(api.mutate).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button',{name:'Decisions, 1 pending'}));expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('Brouillon à conserver');expect(sessionStorage.getItem('macc.decisionDrafts')).toContain('Brouillon à conserver');
});
it('never_ask allows an answer only after manual opening',async()=>{
    api.get.mockResolvedValue(snapshot('never_ask'));render(<DecisionCenter/>);await screen.findByRole('button',{name:'Decisions, 1 pending'});expect(screen.queryByRole('dialog')).not.toBeInTheDocument();fireEvent.click(screen.getByRole('button',{name:'Decisions, 1 pending'}));expect(await screen.findByText(/Full autonomy is active/)).toBeInTheDocument();expect(screen.getByRole('button',{name:'Send answer'})).toBeInTheDocument();expect(api.mutate).not.toHaveBeenCalled();
});
it('does not steal focus when another input is being edited',async()=>{
    const input=document.createElement('input');document.body.append(input);input.focus();try{await act(async()=>{render(<DecisionCenter/>);});expect(screen.queryByRole('dialog')).not.toBeInTheDocument();expect(document.activeElement).toBe(input);}finally{input.remove();}
});
it('ignores malformed stored drafts safely',async()=>{sessionStorage.setItem('macc.decisionDrafts','{"question-1@1":null}');render(<DecisionCenter/>);expect(await screen.findByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('');});
it('requires a separate explicit acceptance before applying a recommended patch',async()=>{
 const data=snapshot();data.decisions[0].request.proposed_patch={operations:[{op:'add_task',task:{id:'FOLLOWUP',title:'Update consumer'}}]};api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');expect(screen.getByText('Add FOLLOWUP: Update consumer')).toBeInTheDocument();fireEvent.click(screen.getByRole('radio',{name:/Conserver SQLite/}));const acceptance=screen.getByLabelText('Apply the exact displayed graph patch with this answer');expect(acceptance).not.toBeChecked();fireEvent.click(acceptance);fireEvent.change(screen.getByLabelText('Additional note (optional)'),{target:{value:'Apply this reviewed patch.'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({option:'sqlite',apply_patch:true})));
});
it('custom answers and advisory feedback clear prior patch acceptance',async()=>{
 const data=snapshot();data.decisions[0].request.proposed_patch={operations:[]};api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.click(screen.getByRole('radio',{name:/Conserver SQLite/}));fireEvent.click(screen.getByLabelText('Apply the exact displayed graph patch with this answer'));fireEvent.click(screen.getByRole('radio',{name:/Custom answer/}));fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Different requirements'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({option:null,apply_patch:false})));
});
it('sends structured evidence and an explicit rejection outcome',async()=>{
 const data=snapshot();data.decisions[0].request.response_fields=[{id:'reason',label:'Architecture rationale',required:true,multiline:true,choices:[]}];api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Rework required.'}});structured();fireEvent.change(screen.getByLabelText('Architecture rationale *'),{target:{value:'The second consumer still uses the previous contract.'}});fireEvent.change(screen.getByLabelText('Response outcome'),{target:{value:'request_changes'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({outcome:'request_changes',fields:{reason:'The second consumer still uses the previous contract.'},apply_patch:false})));
});
it('keeps the exact draft after a failed submission and viewport resize',async()=>{
 api.mutate.mockRejectedValueOnce(new Error('Concurrent answer; refresh request'));render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Conserver les accents éà.\nNe pas supprimer de fichiers.'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));expect(await screen.findByRole('alert')).toHaveTextContent('Concurrent answer');act(()=>{Object.defineProperty(window,'innerWidth',{configurable:true,value:320});window.dispatchEvent(new Event('resize'));});expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('Conserver les accents éà.\nNe pas supprimer de fichiers.');
});
it('has accessible labels and dialog semantics for keyboard and screen reader use',async()=>{
 const {default:axe}=await import('axe-core');render(<DecisionCenter/>);const dialog=await screen.findByRole('dialog');const results=await axe.run(dialog,{rules:{'color-contrast':{enabled:false}}});expect(results.violations.map(v=>v.id)).toEqual([]);
});
it('offers and explicitly accepts the selected alternative patch',async()=>{
 const data=snapshot();data.decisions[0].request.options.push({id:'b',label:'Alternative B',consequences:['Preserve data'],proposed_patch:{operations:[{op:'add_task',task:{id:'TASK_B',title:'Implement B'}}]}});api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.click(screen.getByRole('radio',{name:/Alternative B/}));expect(screen.getByText('Add TASK_B: Implement B')).toBeInTheDocument();fireEvent.click(screen.getByLabelText('Apply the exact displayed graph patch with this answer'));fireEvent.change(screen.getByLabelText('Additional note (optional)'),{target:{value:'B. Ne pas supprimer les données.'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({option:'b',apply_patch:true,text:'B. Ne pas supprimer les données.'})));
});
it('lets a custom answer request planning before implementation resumes',async()=>{
 render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Use a different design'}});fireEvent.change(screen.getByLabelText('Effect on the task plan'),{target:{value:'replan'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({effects:'replan',apply_patch:false})));
});
it('revises a rejected request without manufacturing an answer and preserves drafts',async()=>{
 const data=snapshot();data.decisions[0].status='rejected';api.get.mockResolvedValue(data);render(<DecisionCenter/>);fireEvent.click(await screen.findByRole('button',{name:'Decisions, 0 pending'}));fireEvent.click(screen.getByRole('button',{name:'Revise request'}));fireEvent.change(screen.getByLabelText('Revised question'),{target:{value:'Le contrat révisé convient-il ?'}});expect(api.mutate).not.toHaveBeenCalled();fireEvent.click(screen.getByRole('button',{name:'Submit revised proposal'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'operator',intent:expect.objectContaining({action:'revise',version:1,request:expect.objectContaining({question:'Le contrat révisé convient-il ?'})})})));expect(sessionStorage.getItem('macc.lifecycle.question-1@1')).toContain('Le contrat révisé');
});
it('routes secure answers through an independent approval ticket and explicit apply',async()=>{
 const data=snapshot();data.policy.trust_mode='secure_approval';data.approval_broker_available=true;api.get.mockResolvedValue(data);api.mutate.mockResolvedValue({id:'approval-1',status:'pending'});render(<DecisionCenter/>);await screen.findByRole('dialog');expect(screen.queryByLabelText('Isolated approver attestation JSON')).not.toBeInTheDocument();fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'SQLite'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'approval_begin',intent:expect.objectContaining({action:'answer',input:expect.objectContaining({text:'SQLite'})})})));expect(await screen.findByText(/Independent approval requested/)).toBeInTheDocument();expect(api.mutate).toHaveBeenCalledTimes(1);
});
it('does not dismiss an active never_ask dialog before the authoritative resolution exists',async()=>{
 const data=snapshot();api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Unsent text'}});const pending=snapshot('never_ask');api.get.mockResolvedValue(pending);fireEvent.change(screen.getByLabelText('Autonomy'),{target:{value:'never_ask'}});await screen.findByText(/Waiting for its durable resolution/);expect(screen.getByRole('dialog')).toBeInTheDocument();expect(sessionStorage.getItem('macc.decisionDrafts')).toContain('Unsent text');const resolved=snapshot('never_ask');resolved.decisions[0].status='resolved';api.get.mockResolvedValue(resolved);await waitFor(()=>expect(screen.queryByRole('dialog')).not.toBeInTheDocument(),{timeout:4500});expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'configure'}));expect(api.mutate).not.toHaveBeenCalledWith(expect.objectContaining({action:'answer'}));
});
it('records a manual intervention only with the exact actual result and explicit performed confirmation',async()=>{
 const data=snapshot();data.decisions[0].request.kind='intervention';data.decisions[0].request.options=[];data.decisions[0].request.intervention={action:'Connect the USB device',inaccessible_reason:'No physical access',expected_result:'Return the device identifier',verification:'Report the actual output'};api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');expect(screen.getByText(/Unavailable capability: No physical access/)).toBeInTheDocument();fireEvent.click(screen.getByRole('button',{name:'Send answer'}));expect(api.mutate).not.toHaveBeenCalled();
 structured(true);fireEvent.change(screen.getByLabelText(/Actual observed result \/ command output/),{target:{value:'USB device connected: serial ABC-42\nstatus ready'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));expect(api.mutate).not.toHaveBeenCalled();fireEvent.click(screen.getByLabelText('I performed the requested action'));fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({text:'USB device connected: serial ABC-42\nstatus ready',fields:{intervention_response:'completed',performed:'yes',result:'USB device connected: serial ABC-42\nstatus ready'},outcome:'answer'})));
});
it('requests further investigation without turning that request into consent',async()=>{
 render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText('Response outcome'),{target:{value:'investigate'}});fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Inspect the existing API before I choose.'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({outcome:'investigate',apply_patch:false,text:'Inspect the existing API before I choose.'})));
});
it('requires explicit approval conditions and sends their exact task reference',async()=>{
 render(<DecisionCenter/>);await screen.findByRole('dialog');structured();fireEvent.click(screen.getByRole('button',{name:'Add approval condition'}));fireEvent.change(screen.getByLabelText('Condition description'),{target:{value:'Deliver device verification'}});fireEvent.change(screen.getByLabelText('Verification task ID (must be delivered)'),{target:{value:'VERIFY-USB'}});fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Approve after verification'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({conditions:[expect.objectContaining({description:'Deliver device verification',task_id:'VERIFY-USB'})]})));
});
it('never shares retained evidence merely by selecting it as an answer attachment',async()=>{
 const data=snapshot();data.artifacts=[{id:'artifact-1',digest:'abc',label:'device-output.txt',media_type:'text/plain',size:12,recorded_at:'2026-11-03T19:00:00Z',share_content:false,permission_version:0}];api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.click(screen.getByLabelText('device-output.txt (12 bytes)'));expect(api.mutate).not.toHaveBeenCalled();fireEvent.click(screen.getByRole('button',{name:'Review sharing file contents with AI tools'}));expect(api.mutate).not.toHaveBeenCalled();fireEvent.click(screen.getByRole('button',{name:'Allow this file in the configured AI context'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'operator',intent:expect.objectContaining({action:'evidence_permission',id:'artifact-1',version:0,share:true})})));
});
it('guides a reconnected note to the exact missing intervention fields before any API call',async()=>{
 const data=snapshot();const request=data.decisions[0].request;request.kind='intervention';request.options=[];request.intervention={action:'Restore the existing ADB forward',inaccessible_reason:'No USB access',expected_result:'Port and actual ADB state'};request.response_fields=[{id:'port_output',label:'Forwarded port and ADB output',required:true,multiline:true,choices:[]}];api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');
 structured(true);fireEvent.change(screen.getByLabelText('Additional note (optional)'),{target:{value:'reconnected !'}});
 fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 expect(api.mutate).not.toHaveBeenCalled();expect(screen.getByLabelText('I performed the requested action')).toHaveFocus();expect(screen.getByLabelText('I performed the requested action')).not.toBeChecked();expect(screen.getByRole('alert')).toHaveTextContent('Your response has not been sent');
 expect(screen.getByLabelText('Additional note (optional)')).toHaveValue('reconnected !');
 fireEvent.change(screen.getByLabelText('Forwarded port and ADB output *'),{target:{value:'5037; adb get-state: device'}});
 fireEvent.change(screen.getByLabelText(/Actual observed result \/ command output/),{target:{value:'Listener restored. Device is visible.'}});
 fireEvent.click(screen.getByLabelText('I performed the requested action'));
 fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({fields:{intervention_response:'completed',performed:'yes',result:'Listener restored. Device is visible.',port_output:'5037; adb get-state: device'},text:'reconnected !'})));
});
it('allows an honest inability response without inventing an intervention result',async()=>{
 const data=snapshot();data.decisions[0].request.kind='intervention';data.decisions[0].request.options=[];data.decisions[0].request.intervention={action:'Connect the device',inaccessible_reason:'No USB access',expected_result:'Actual device output'};data.decisions[0].request.response_fields=[{id:'output',label:'Device output',required:true,multiline:true,choices:[]}];api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText('Response outcome'),{target:{value:'reject'}});fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'I do not have the device with me.'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({outcome:'reject',fields:{},text:'I do not have the device with me.'})));
});
it('keeps server validation feedback visible across polling refreshes',async()=>{
 api.mutate.mockRejectedValueOnce(new Error('The exact request has expired'));render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Draft to preserve'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));expect(await screen.findByRole('alert')).toHaveTextContent('expired');
 await waitFor(()=>expect(api.get.mock.calls.length).toBeGreaterThanOrEqual(2),{timeout:4500});expect(screen.getByRole('alert')).toHaveTextContent('expired');expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('Draft to preserve');
});
it('offers an explicit current-version review while preserving an older draft',async()=>{
 render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'Response to version one'}});const newer=snapshot();newer.decisions[0].version=2;api.get.mockResolvedValue(newer);
 const review=await screen.findByRole('button',{name:'Review latest request'},{timeout:4500});expect(screen.getByRole('button',{name:'Send answer'})).toBeDisabled();expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('Response to version one');fireEvent.click(review);expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('');expect(sessionStorage.getItem('macc.decisionDrafts')).toContain('Response to version one');expect(api.mutate).not.toHaveBeenCalled();
});
it('closes after a durably recorded choice and shows a short receipt',async()=>{
 const initial=snapshot();api.get.mockResolvedValue(initial);render(<DecisionCenter/>);await screen.findByRole('dialog');
 fireEvent.click(screen.getByRole('radio',{name:/Conserver SQLite/}));
 const recorded=snapshot();recorded.decisions[0].status='resolved';recorded.decisions[0].version=2;recorded.decisions[0].resolution={answered_version:1,text:'Conserver SQLite',selected_option_id:'sqlite',actor:'operator',origin:'human_local_trust',recorded_at:'2026-11-07T12:00:00Z',advisory:false};
 api.get.mockResolvedValue(recorded);api.mutate.mockResolvedValue(recorded.decisions[0]);
 fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
 expect(screen.getByRole('status')).toHaveTextContent('Response recorded.');
 expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({text:'Conserver SQLite',option:'sqlite'}));
});
it('sends a single yes/no field without forcing a second written answer',async()=>{
 const data=snapshot();data.decisions[0].request.options=[];data.decisions[0].request.response_fields=[{id:'ready',label:'Is access restored?',required:true,multiline:false,choices:['yes','no']}];api.get.mockResolvedValue(data);
 render(<DecisionCenter/>);await screen.findByRole('dialog');structured();fireEvent.click(screen.getByRole('button',{name:'yes'}));fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({text:'yes',fields:{ready:'yes'}})));
});
it('does not close or discard a custom answer when saving fails',async()=>{
 api.mutate.mockRejectedValue(new Error('Not recorded'));render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'My own answer'}});fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 expect(await screen.findByRole('alert')).toHaveTextContent('Not recorded');expect(screen.getByRole('dialog')).toBeInTheDocument();expect(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/)).toHaveValue('My own answer');
});
it('never treats a pending approval ticket as a recorded answer even if a poll shows another resolution',async()=>{
 const initial=snapshot();initial.policy.trust_mode='secure_approval';initial.approval_broker_available=true;api.get.mockResolvedValue(initial);render(<DecisionCenter/>);await screen.findByRole('dialog');fireEvent.change(screen.getByLabelText(/Your response|Answer \/ conditions \/ remarks/),{target:{value:'My proposed response'}});
 const elsewhere=snapshot();elsewhere.policy=initial.policy;elsewhere.approval_broker_available=true;elsewhere.decisions[0].status='resolved';elsewhere.decisions[0].resolution={text:'Another response',selected_option_id:null,actor:'someone else',origin:'human_secure_approval',recorded_at:'2026-11-07T12:00:00Z',advisory:false};api.get.mockResolvedValue(elsewhere);api.mutate.mockResolvedValue({id:'approval-ticket',status:'pending'});
 fireEvent.click(screen.getByRole('button',{name:'Send answer'}));await waitFor(()=>expect(api.mutate).toHaveBeenCalled());await screen.findByText(/Independent approval requested/);expect(screen.getByRole('dialog')).toBeInTheDocument();expect(screen.queryByText('Response recorded.')).not.toBeInTheDocument();expect(sessionStorage.getItem('macc.decisionDrafts')).toContain('My proposed response');
});
it('never_ask shows an explicit external block without asking or pretending it was resolved',async()=>{
 const data=snapshot('never_ask');data.decisions[0].status='blocked_external';data.decisions[0].request.kind='intervention';
 api.get.mockResolvedValue(data);render(<DecisionCenter/>);
 expect(await screen.findByText(/Blocked: external intervention or supervisor recovery required/)).toBeInTheDocument();
 expect(screen.queryByRole('dialog')).not.toBeInTheDocument();expect(api.mutate).not.toHaveBeenCalled();
 fireEvent.click(screen.getByRole('button',{name:'Decisions, 0 pending'}));
 expect(await screen.findByText('Blocked: prerequisite unavailable')).toBeInTheDocument();
 expect(screen.getByRole('button',{name:'Send answer'})).toBeInTheDocument();expect(screen.queryByText('Recorded response')).not.toBeInTheDocument();
 structured(true);fireEvent.change(screen.getByLabelText(/Actual observed result/),{target:{value:'Device connected'}});
 fireEvent.click(screen.getByLabelText('I performed the requested action'));
 fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
 await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'answer',id:decision.id,version:1,fields:expect.objectContaining({performed:'yes',result:'Device connected'})})));
});

it('opens the chosen external decision from the Inbox in never_ask', async () => {
  const data = snapshot('never_ask');
  data.decisions = [decision, { ...decision, id: 'external', status: 'blocked_external',
    request: { ...decision.request, question: 'Which device must be connected?' } }];
  api.get.mockResolvedValue(data);
  render(<MemoryRouter initialEntries={['/ops/inbox/decisions']}><DecisionCenter /><Inbox section="decisions" /></MemoryRouter>);
  expect(await screen.findByRole('link', { name: 'Decisions (2)' })).toBeInTheDocument();
  expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: /Which device must be connected/ }));
  expect(await screen.findByRole('dialog', { name: 'Which device must be connected?' })).toBeInTheDocument();
  expect(api.mutate).not.toHaveBeenCalled();
});

it('opens an intervention in neutral text mode and routes a custom instruction without claimed evidence',async()=>{
  const data=snapshot();data.decisions[0].request.kind='intervention';
  data.decisions[0].request.response_fields=[{id:'device',label:'Device proof',required:true,multiline:true,choices:[]}];
  api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');
  expect(screen.getByLabelText('Your response')).toHaveFocus();
  expect(screen.queryByLabelText('I performed the requested action')).not.toBeInTheDocument();
  expect(screen.queryByLabelText('Device proof *')).not.toBeInTheDocument();
  const text='Use the current configuration.\nKeep verification pending and report.';
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:text}});
  fireEvent.click(screen.getByRole('button',{name:'Defer verification and continue implementation'}));
  expect(screen.getByLabelText('Your response')).toHaveValue(text);
  expect(api.mutate).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({response_mode:'custom',effects:'replan',text,fields:{},option:null,apply_patch:false})));
});

function consequenceSnapshot() {
  const data=snapshot();
  data.decisions[0].request.topic='supervisor-response:original-answer';
  data.decisions[0].request.question='Defer Windows verification and continue implementation?';
  data.decisions[0].request.recommended_option_id='apply';
  data.decisions[0].request.options=[{id:'apply',label:'Apply proposed changes',consequences:['Windows verification remains required before release.'],proposed_patch:{plan_id:'plan',base_graph_version:1,reason:'Preserve outstanding verification',operations:[{op:'add_task',task:{id:'VERIFY-WINDOWS',title:'Verify on Windows 24H2'}}]}}];
  data.decisions[0].request.context=JSON.stringify({source_decision:{id:'original',version:2},original_response:{text:'  Continue implementation.\nKeep Windows verification pending.  '},proposal:{action:'replan',acknowledgement:'exact-response-digest',interpretation:'Keep Windows verification pending',patch:data.decisions[0].request.options[0].proposed_patch}});
  return data;
}
it('explicitly accepts a context-only proposal without claiming plan changes or successful verification',async()=>{
  const data=consequenceSnapshot(),current=data.decisions[0];
  const context=JSON.parse(current.request.context);
  context.proposal={action:'context',acknowledgement:'exact-response-digest',interpretation:'The existing task contract already covers this instruction.',patch:null,configuration:null};
  current.request.options[0].proposed_patch=null;
  current.request.context=JSON.stringify(context);
  const original=current.request.context;
  api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');
  expect(screen.getByText('No plan or configuration changes. Accepting this context does not mark any verification as successful.')).toBeInTheDocument();
  const button=screen.getByRole('button',{name:'Accept context proposal'});
  expect(button).toHaveAttribute('aria-pressed','false');
  expect(api.mutate).not.toHaveBeenCalled();
  const exact='  Keep this clarification as context, not evidence.  ';
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:exact}});
  fireEvent.click(button);
  expect(button).toHaveAttribute('aria-pressed','true');
  expect(api.mutate).not.toHaveBeenCalled();
  expect(screen.getByLabelText('Additional note (optional)')).toHaveValue(exact);
  expect(screen.queryByLabelText('Apply the exact displayed graph patch with this answer')).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({id:current.id,version:1,response_mode:'structured',option:'apply',apply_patch:false,text:exact,fields:{},effects:'auto'})));
  expect(current.request.context).toBe(original);
});
it.each([false,true])('previews configuration effects with combined patch=%s before any explicit send',async combined=>{
  const data=consequenceSnapshot(),current=data.decisions[0];
  const context=JSON.parse(current.request.context);
  context.proposal.configuration={expected_revision:'configuration-revision-42',changes:{'/automation/coordinator/max_parallel':2,'/tools/config/codex/model':'reviewed-model'}};
  if(!combined){context.proposal.action='context';context.proposal.patch=null;current.request.options[0].proposed_patch=null;}
  current.request.context=JSON.stringify(context);
  const original=current.request.context;
  api.get.mockResolvedValue(data);render(<DecisionCenter/>);await screen.findByRole('dialog');
  const preview=screen.getByLabelText('Exact supervisor proposal');
  expect(preview).toHaveTextContent('configuration-revision-42');
  expect(preview).toHaveTextContent('/automation/coordinator/max_parallel');
  expect(preview).toHaveTextContent('reviewed-model');
  if(combined) expect(preview).toHaveTextContent('VERIFY-WINDOWS');
  expect(screen.getByText('Continue implementation. Keep Windows verification pending.')).toBeInTheDocument();
  const button=screen.getByRole('button',{name:'Apply proposed changes'});
  expect(button).toHaveAttribute('aria-pressed','false');
  expect(api.mutate).not.toHaveBeenCalled();
  const exact='  My note stays exactly as typed.\nDo not mark checks passed.  ';
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:exact}});
  fireEvent.click(button);
  expect(button).toHaveAttribute('aria-pressed','true');
  expect(api.mutate).not.toHaveBeenCalled();
  expect(screen.getByLabelText('Additional note (optional)')).toHaveValue(exact);
  if(!combined) expect(screen.queryByLabelText('Apply the exact displayed graph patch with this answer')).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({id:current.id,version:1,response_mode:'structured',option:'apply',apply_patch:combined,text:exact,fields:{}})));
  expect(current.request.context).toBe(original);
});
it('does not expose direct approval for malformed combined configuration context',async()=>{
  const data=consequenceSnapshot();const context=JSON.parse(data.decisions[0].request.context);
  context.proposal.configuration={expected_revision:'',changes:{'/automation/coordinator/max_parallel':2}};
  data.decisions[0].request.context=JSON.stringify(context);api.get.mockResolvedValue(data);
  render(<DecisionCenter/>);await screen.findByRole('dialog');
  expect(screen.queryByRole('button',{name:'Apply proposed changes'})).not.toBeInTheDocument();
  expect(screen.getByRole('alert')).toHaveTextContent('cannot be verified');
  expect(api.mutate).not.toHaveBeenCalled();
});
it('keeps a custom response to a supervisor consequence request neutral even with a recommended apply option',async()=>{
  api.get.mockResolvedValue(consequenceSnapshot());render(<DecisionCenter/>);await screen.findByRole('dialog');
  expect(screen.getByLabelText('Exact supervisor proposal')).toHaveTextContent('VERIFY-WINDOWS');
  expect(screen.getByRole('button',{name:'Apply proposed changes'})).toHaveAttribute('aria-pressed','false');
  expect(api.mutate).not.toHaveBeenCalled();
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:'Do not apply yet; explain the remaining release obligations.'}});
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({response_mode:'custom',option:null,apply_patch:false,fields:{}})));
});
it('offers exact proposal approval directly without opening More or fabricating a performed result',async()=>{
  api.get.mockResolvedValue(consequenceSnapshot());render(<DecisionCenter/>);await screen.findByRole('dialog');
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:'Keep the Windows gate pending.'}});
  fireEvent.click(screen.getByRole('button',{name:'Apply proposed changes'}));
  expect(api.mutate).not.toHaveBeenCalled();
  expect(screen.getByText(/Exact proposal selected for approval/)).toBeInTheDocument();
  expect(screen.getByLabelText('Additional note (optional)')).toHaveValue('Keep the Windows gate pending.');
  expect(screen.getByLabelText('Apply the exact displayed graph patch with this answer')).toBeChecked();
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({response_mode:'structured',option:'apply',apply_patch:true,fields:{},text:'Keep the Windows gate pending.',effects:'auto'})));
});
it('returning to custom clears exact-proposal consent and preserves the message',async()=>{
  api.get.mockResolvedValue(consequenceSnapshot());render(<DecisionCenter/>);await screen.findByRole('dialog');
  fireEvent.change(screen.getByLabelText('Your response'),{target:{value:'Please reconsider.'}});
  fireEvent.click(screen.getByRole('button',{name:'Apply proposed changes'}));
  fireEvent.click(screen.getByRole('button',{name:'Write a custom answer'}));
  expect(screen.getByLabelText('Your response')).toHaveValue('Please reconsider.');
  expect(screen.getByRole('button',{name:'Apply proposed changes'})).toHaveAttribute('aria-pressed','false');
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({response_mode:'custom',option:null,apply_patch:false})));
});
it('exact proposal approval still requires the configured independent approval connector',async()=>{
  const data=consequenceSnapshot();data.policy.trust_mode='secure_approval';data.approval_broker_available=true;
  api.get.mockResolvedValue(data);api.mutate.mockResolvedValue({id:'ticket',status:'pending'});
  render(<DecisionCenter/>);await screen.findByRole('dialog');
  fireEvent.click(screen.getByRole('button',{name:'Apply proposed changes'}));
  fireEvent.click(screen.getByRole('button',{name:'Send answer'}));
  await waitFor(()=>expect(api.mutate).toHaveBeenCalledWith(expect.objectContaining({action:'approval_begin',intent:expect.objectContaining({action:'answer',input:expect.objectContaining({response_mode:'structured',option:'apply',apply_patch:true,fields:{}})})})));
  expect(api.mutate).toHaveBeenCalledTimes(1);
  expect(screen.getByRole('dialog')).toBeInTheDocument();
});
it('disables direct approval when the proposal request changes while its preview is open',async()=>{
  api.get.mockResolvedValue(consequenceSnapshot());render(<DecisionCenter/>);await screen.findByRole('dialog');
  const changed=consequenceSnapshot();changed.decisions[0].version=2;api.get.mockResolvedValue(changed);
  await screen.findByRole('button',{name:'Review latest request'},{timeout:4500});
  expect(screen.getByRole('button',{name:'Apply proposed changes'})).toBeDisabled();
  expect(screen.getByRole('button',{name:'Send answer'})).toBeDisabled();
  expect(api.mutate).not.toHaveBeenCalled();
});

it('shows the qualification path, revision and exact added step before confirming', async () => {
  const data = snapshot();
  const current = data.decisions[0];
  current.version = 3;
  current.publications = {sqlite: {
    edit: {source: 'release/014.json', task_id: 'VERIFY', append_step: 'Record both observations'},
    base_version: 2, previous_steps: ['Retain the original evidence'],
  }};
  api.get.mockResolvedValue(data);
  render(<DecisionCenter/>);
  await screen.findByRole('dialog');
  expect(screen.getByText('Review qualification PRD change · release/014.json · sqlite')).toBeVisible();
  expect(screen.getByText('VERIFY · plan v2')).toBeVisible();
  expect(screen.getByText(/\+ Record both observations/)).toBeVisible();
  expect(api.mutate).not.toHaveBeenCalled();
});
