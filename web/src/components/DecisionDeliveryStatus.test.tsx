import {render,screen} from '@testing-library/react';
import {it,expect} from 'vitest';
import {DecisionDeliveryStatus} from './DecisionDeliveryStatus';
import type {Decision,DecisionSnapshot} from '../api/decisions';
it('shows per-PRD results including source failures without a response job',()=>{
  const current={id:'d',version:2,resolution:{answered_version:0,text:'Apply project-wide',response_mode:'custom',instruction_scope:'project'}} as Decision;
  const snapshot={project_instructions:[{id:'directive',version:1,original:current,status:'active'}],project_instruction_plans:[
    {directive_id:'directive',directive_version:1,source:'one.json',status:'applied',detail:'Plan published'},
    {directive_id:'directive',directive_version:1,source:'two.json',status:'error',detail:'Source changed; review its exact diff',response_id:null},
    {directive_id:'old',directive_version:1,source:'obsolete.json',status:'error',detail:'Old response'}
  ]} as DecisionSnapshot;
  render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText('Project instruction: 2 PRD result(s)')).toBeInTheDocument();
  expect(screen.getByText('two.json')).toBeInTheDocument();
  expect(screen.getByText('Source changed; review its exact diff')).toBeInTheDocument();
  expect(screen.queryByText('obsolete.json')).not.toBeInTheDocument();
});
it('never presents a previous answer version as verified delivery of the current response',()=>{
  const current={id:'d',version:2,resolution:{text:'New answer'}} as Decision;
  const snapshot={enabled:true,policy:{enabled:true,human_question_min_risk:"high",trust_mode:"local_trust",max_context_bytes:131072,max_request_bytes:65536,mandatory_human_triggers:[]},decisions:[],events:[],plan:null,delivery:[{task:'A',phase:'review',current:false,delivered:true,acknowledged:true,decisions:[{id:'d',version:1}],compliance:{d:{status:'pass',evidence:'Old answer'}}}]} as DecisionSnapshot;
  const {rerender}=render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText(/Delivery pending/)).toBeInTheDocument();expect(screen.queryByText('Old answer')).not.toBeInTheDocument();
  snapshot.delivery![0].decisions[0].version=2;
  rerender(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText('Refresh required')).toBeInTheDocument();expect(screen.getByText(/pass Old answer/)).toBeInTheDocument();
});
it('correlates supervisor processing to the original answer across later decision versions',()=>{
  const current={id:'d',version:4,resolution:{answered_version:2,text:'Use current config',response_mode:'custom'}} as Decision;
  const snapshot={supervisor_responses:[
    {id:'old',plan_id:'p',decision_id:'d',answer_version:1,status:'applied',recorded_at:'old',interpretation:'Obsolete interpretation'},
    {id:'new',plan_id:'p',decision_id:'d',answer_version:3,status:'awaiting_approval',recorded_at:'recorded time',delivered_at:'delivered time',acknowledged_at:'ack time',applied_at:null,interpretation:'Defer Windows checks',detail:'Review required',proposal_decision_id:'proposal-2'},
  ]} as DecisionSnapshot;
  render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.queryByText(/Obsolete interpretation/)).not.toBeInTheDocument();
  expect(screen.getByText('Recipient: supervisor · Authorization required')).toBeInTheDocument();
  for(const text of ['recorded time','delivered time','ack time','Not applied','Review required']) expect(screen.getByText(text)).toBeInTheDocument();
  expect(screen.getByText(/proposal-2/)).toBeInTheDocument();
  expect(screen.getByText(/Recipient: worker/)).toBeInTheDocument();
});
it('matches a recovered legacy job by its immutable original response, never a replaced answer',()=>{
  const current={id:'d',version:7,resolution:{answered_version:1,text:'Keep the actual config',recorded_at:'recorded',actor:'Operator',origin:'human',response_mode:'custom'}} as Decision;
  const snapshot={supervisor_responses:[{id:'recovered',plan_id:'p',decision_id:'d',answer_version:6,status:'queued',recorded_at:'recovered',original:{resolution:current.resolution}}]} as DecisionSnapshot;
  const {rerender}=render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText('Recipient: supervisor · Waiting for supervisor')).toBeInTheDocument();
  rerender(<DecisionDeliveryStatus current={{...current,resolution:{...current.resolution!,text:'Replacement instruction',answered_version:6}}} snapshot={snapshot}/>);
  expect(screen.queryByText('Recipient: supervisor · Waiting for supervisor')).not.toBeInTheDocument();
  expect(screen.getByText(/Supervisor processing status unavailable/)).toBeInTheDocument();
});
it('keeps queued processing explicit without implying that a supervisor was started',()=>{
  const current={id:'d',version:1,resolution:{text:'Continue'}} as Decision;
  const snapshot={supervisor_responses:[{id:'r',plan_id:'p',decision_id:'d',answer_version:1,status:'queued',recorded_at:'now'}]} as DecisionSnapshot;
  render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText(/If it is stopped, start it explicitly/)).toBeInTheDocument();
  expect(screen.getByText('Not applied')).toBeInTheDocument();
});
it('distinguishes applied effects from a blocked worker resume and actual context acknowledgement',()=>{
  const current={id:'d',version:2,resolution:{answered_version:0,text:'Continue'}} as Decision;
  const response={id:'r',plan_id:'p',decision_id:'d',answer_version:1,status:'applied',recorded_at:'recorded',applied_at:'applied',resume:[{plan_id:'p',task_id:'A',graph_version:2,status:'needs_review',checkpoint_id:'kept-id',review_sha256:'kept-digest',reason:'Final checkpoint missing; review retained files',blocks_launch:true}]} as NonNullable<DecisionSnapshot['supervisor_responses']>[number];
  const snapshot={supervisor_responses:[response]} as DecisionSnapshot;
  const {rerender}=render(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.getByText('Recipient: supervisor · Changes applied')).toBeInTheDocument();
  expect(screen.getByText(/plan v2 · needs review/)).toBeInTheDocument();
  expect(screen.getByText(/Worker started: Not observed/)).toBeInTheDocument();
  expect(screen.getByText('kept-id')).toBeVisible();
  expect(screen.getByText('kept-digest')).toBeVisible();
  expect(screen.getByText(/Inbox → .*Reviews/)).toBeVisible();
  response.resume![0]={...response.resume![0],status:'context_acknowledged',worker_started_at:'started',acknowledged_at:'ack observed',blocks_launch:false};
  rerender(<DecisionDeliveryStatus current={current} snapshot={snapshot}/>);
  expect(screen.queryByText('kept-digest')).toBeNull();
  expect(screen.getByText(/Context ACK observed: ack observed/)).toBeInTheDocument();
});
