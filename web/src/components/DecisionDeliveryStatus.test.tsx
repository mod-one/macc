import {render,screen} from '@testing-library/react';
import {it,expect} from 'vitest';
import {DecisionDeliveryStatus} from './DecisionDeliveryStatus';
import type {Decision,DecisionSnapshot} from '../api/decisions';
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
