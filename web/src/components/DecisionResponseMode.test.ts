import {expect,it} from 'vitest';
import type {Decision} from '../api/decisions';
import {approveSupervisorProposal, changeResponseMode, customResponse, decisionAnswer, deferVerification, responseProblems, supervisorProposal, type DecisionDraft} from './decisionResponse';
const request=():Decision=>({id:'a',version:1,status:'pending_human',effective_risk:'high',resolution:null,request:{task_id:'A',kind:'intervention',question:'Provide device or defer?',context:'No USB',recommendation:'Provide',recommended_option_id:'provide',affected_tasks:['A'],options:[{id:'provide',label:'Provide access',consequences:[],intervention_response:'completed'},{id:'defer',label:'Keep unverified',consequences:[],intervention_response:'defer_observation'}],response_fields:[{id:'device',label:'Actual device output',required:true,multiline:true,choices:[]}]}});
const draft=():DecisionDraft=>({text:'',option:'defer',advisory:false});
it('broad prose never broadens scope and structured approval cannot inherit project scope',()=>{
  const d:DecisionDraft={text:'Apply this to every project and PRD',option:'',advisory:false};
  expect(decisionAnswer(request(),d)).not.toHaveProperty('instruction_scope');
  expect(decisionAnswer(request(),{...d,instructionScope:'project'})).toHaveProperty('instruction_scope','project');
  expect(decisionAnswer(request(),{...d,instructionScope:'project',responseMode:'structured',option:'defer'})).not.toHaveProperty('instruction_scope');
});
it('sends an explicit typed deferral without inventing an action, text or observations',()=>{
  const r=request(),d=draft();expect(responseProblems(r,d)).toEqual({});
  const sent=decisionAnswer(r,d);expect(sent.option).toBe('defer');expect(sent.text).toContain('unverified');expect(sent.fields).not.toHaveProperty('performed');
});
it('still requires real results and requested device output for a completed action',()=>{
  const r=request(),d={...draft(),option:'provide'};
  expect(responseProblems(r,d)).toHaveProperty('performed');expect(responseProblems(r,d)).toHaveProperty('result');expect(responseProblems(r,d)).toHaveProperty('device');
});
it('explicitly changing a legacy provide response clears contradictory claims',()=>{
  const r=request();delete r.request.options[0].intervention_response;
  const d={...draft(),option:'provide',fields:{performed:'yes',result:'yes'}};
  const next={...d,...changeResponseMode(r,d,'defer_observation')};
  expect(next.option).toBe('');expect(next.fields).toEqual({intervention_response:'defer_observation'});expect(responseProblems(r,next)).toEqual({});
});
it('fact confirmation preserves required facts and inability uses rejection',()=>{
  const r=request(),d={...draft(),option:'',fields:{intervention_response:'confirm_fact'}};
  expect(responseProblems(r,d)).toHaveProperty('device');expect(responseProblems(r,d)).not.toHaveProperty('performed');
  const unable={...d,...changeResponseMode(r,d,'unable')};expect(unable.outcome).toBe('reject');expect(responseProblems(r,unable)).toEqual({});
});
it('sends exact custom text without inventing fields or accepting an option',()=>{
  const r=request(),d={text:'  Use Windows 22H2.\nReport and continue.  ',option:'',advisory:false};
  expect(responseProblems(r,d)).toEqual({});
  expect(decisionAnswer(r,d)).toMatchObject({response_mode:'custom',text:d.text,option:null,fields:{},conditions:[],apply_patch:false});
  expect(responseProblems(r,{...d,text:'  '})).toHaveProperty('text');
});
it('a custom answer to an approval is not an approval with fabricated evidence',()=>{
  const r=request();r.request.kind='approval';
  const d={text:'Please adapt this proposal.',option:'',advisory:false};
  expect(responseProblems(r,d)).toEqual({});
  expect(decisionAnswer(r,d)).toMatchObject({response_mode:'custom',fields:{},apply_patch:false});
});
it('switching to custom explicitly clears structured claims but preserves text and attachments',()=>{
  const d:DecisionDraft={text:'Do not change my words',option:'provide',advisory:false,artifacts:[{id:'proof',digest:'abc'}],fields:{performed:'yes',result:'passed'},applyPatch:true};
  const next={...d,...customResponse(d)};
  expect(decisionAnswer(request(),next)).toMatchObject({response_mode:'custom',text:d.text,artifacts:d.artifacts,fields:{},option:null,apply_patch:false});
});
it('defer shortcut requests reconciliation without overwriting existing words or claiming success',()=>{
  const d:DecisionDraft={text:'My specific environment instruction',option:'provide',advisory:false};
  const next={...d,...deferVerification(d)};
  expect(next.text).toBe(d.text);
  expect(decisionAnswer(request(),next)).toMatchObject({response_mode:'custom',effects:'replan',fields:{},option:null,apply_patch:false});
  expect(deferVerification({...d,text:''}).text).toContain('Do not mark deferred checks as passed');
});
it('opening structured fields cannot synthesize a neutral label as an answer',()=>{
  const d:DecisionDraft={text:'',option:'',advisory:false,responseMode:'structured'};
  expect(responseProblems(request(),d)).toHaveProperty('text');
  expect(decisionAnswer(request(),d).text).toBe('');
});
it('offers the exact apply patch only on a supervisor consequence request, never from an unrelated recommendation',()=>{
  const r=request();r.request.options=[{id:'apply',label:'Apply proposed changes',consequences:[]}];
  const d:DecisionDraft={text:'My note',option:'',advisory:false};
  expect(supervisorProposal(r)).toBeNull();
  r.request.topic='supervisor-response:answer';
  expect(approveSupervisorProposal(r,d)).toBeNull();
  r.request.proposed_patch={operations:[]};r.request.recommended_option_id='another-option';
  expect(approveSupervisorProposal(r,d)).toBeNull();
  r.request.options[0].proposed_patch={operations:[{op:'add_task',task:{id:'VERIFY'}}]};
  r.request.kind='decision';
  r.request.context=JSON.stringify({source_decision:{id:'original',version:2},original_response:{text:'Keep checks pending'},proposal:{action:'replan',acknowledgement:'digest',interpretation:'Preserve checks',patch:r.request.options[0].proposed_patch}});
  const choice=approveSupervisorProposal(r,d)!;
  expect(choice).toMatchObject({responseMode:'structured',option:'apply',applyPatch:true});
  expect({...d,...choice}.text).toBe('My note');
  delete r.request.topic;
  expect(approveSupervisorProposal(r,d)).toBeNull();
});
it('binds configuration consent to the exact current proposal, never the default apply option',()=>{
  const r=request();r.request.kind='decision';r.request.response_fields=[];r.request.topic='supervisor-response:original';
  r.request.options=[{id:'apply',label:'Apply proposed changes',consequences:[]}];
  const context={source_decision:{id:'original',version:2},original_response:{text:'  Keep my instruction unchanged.  '},proposal:{action:'context',acknowledgement:'digest',interpretation:'Adjust parallelism',configuration:{expected_revision:'revision-1',changes:{'/automation/coordinator/max_parallel':2}}}};
  r.request.context=JSON.stringify(context);
  const d:DecisionDraft={text:'  My exact note.  ',option:'',responseMode:'custom',advisory:false};
  expect(decisionAnswer(r,d)).toMatchObject({text:d.text,response_mode:'custom',option:null,apply_patch:false});
  expect(responseProblems(r,{...d,responseMode:'structured',option:'apply'})).toHaveProperty('text');
  const approved={...d,...approveSupervisorProposal(r,d)};
  expect(responseProblems(r,approved)).toEqual({});
  expect(decisionAnswer(r,approved)).toMatchObject({text:d.text,option:'apply',apply_patch:false});
  context.proposal.configuration.changes['/automation/coordinator/max_parallel']=4;
  r.request.context=JSON.stringify(context);
  expect(responseProblems(r,approved)).toHaveProperty('text');
  expect(()=>decisionAnswer(r,approved)).toThrow('exact current supervisor proposal');
  expect(context.original_response.text).toBe('  Keep my instruction unchanged.  ');
});
it.each(['{broken',JSON.stringify({proposal:{action:'context',configuration:{changes:{}}}})])('fails closed on malformed native context %s',context=>{
  const r=request();r.request.kind='decision';r.request.topic='supervisor-response:original';
  r.request.options=[{id:'apply',label:'Apply proposed changes',consequences:[],proposed_patch:{operations:[]}}];
  r.request.context=context;
  expect(supervisorProposal(r)).toBeNull();
  expect(approveSupervisorProposal(r,{text:'My note',option:'',advisory:false})).toBeNull();
});
it('allows explicit context-only acceptance but rejects no-effect replan and unknown actions',()=>{
  const r=request();r.request.kind='decision';r.request.response_fields=[];r.request.topic='supervisor-response:original';
  r.request.options=[{id:'apply',label:'Apply proposed changes',consequences:[],proposed_patch:null}];
  const context={source_decision:{id:'original',version:2},original_response:{text:'  My original instruction.  '},proposal:{action:'context',acknowledgement:'digest',interpretation:'The current contract is sufficient.',patch:null,configuration:null}};
  r.request.context=JSON.stringify(context);
  const d:DecisionDraft={text:'  Context, not proof.  ',option:'',responseMode:'custom',advisory:false};
  expect(supervisorProposal(r)).not.toBeNull();
  expect(decisionAnswer(r,d)).toMatchObject({response_mode:'custom',option:null,apply_patch:false,text:d.text});
  expect(responseProblems(r,{...d,responseMode:'structured',option:'apply'})).toHaveProperty('text');
  const accepted={...d,...approveSupervisorProposal(r,d)};
  expect(responseProblems(r,accepted)).toEqual({});
  expect(decisionAnswer(r,accepted)).toMatchObject({response_mode:'structured',option:'apply',apply_patch:false,text:d.text,fields:{}});
  for(const action of ['replan','clarify','keep_blocked','unknown']) {
    context.proposal.action=action;r.request.context=JSON.stringify(context);
    expect(supervisorProposal(r)).toBeNull();
    expect(responseProblems(r,accepted)).toHaveProperty('text');
  }
  expect(context.original_response.text).toBe('  My original instruction.  ');
});
