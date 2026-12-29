import { sendJson } from './client';
import type {ApiPendingApproval} from './models';
export type AutonomyMode = 'low' | 'medium' | 'high' | 'critical' | 'never_ask';
export interface DecisionPolicy { enabled: boolean; human_question_min_risk: AutonomyMode; max_context_bytes: number; max_request_bytes: number; trust_mode: string; mandatory_human_triggers: string[] }
export type AnswerMode = 'custom' | 'structured';
export type InstructionScope = 'task' | 'project';
export interface ProjectInstruction {
  id: string; version: number; project_id: string; reference_branch: string;
  original: Decision; policy_digest: string; recorded_at: string;
  status: 'active' | 'revoked' | 'superseded';
}
export interface ProjectInstructionPlan {
  directive_id: string; directive_version: number; plan_id: string | null;
  source: string; response_id: string | null; graph_digest: string;
  status: 'pending' | 'proposal' | 'awaiting_approval' | 'applied' | 'no_change' | 'error';
  detail: string;
  source_error?: string | null;
}
export interface DecisionSnapshot { project_instructions?: ProjectInstruction[]; project_instruction_plans?: ProjectInstructionPlan[] }
export type InterventionResponse = 'custom' | 'completed' | 'confirm_fact' | 'defer_observation' | 'unable';
export interface ResponseResume {
  origin_run_id?: string | null; origin_epoch?: number | null; origin_claim_id?: string | null;
  plan_id: string; task_id: string; graph_version: number; status: string;
  checked_at?: string | null; reason?: string | null; checkpoint_id?: string | null; review_sha256?: string | null;
  attempt_id?: string | null; phase?: string | null; context_digest?: string | null;
  worker_started_at?: string | null; acknowledged_at?: string | null; blocks_launch?: boolean;
}
export interface SupervisorResponse {
  resume?: ResponseResume[];
  id: string; plan_id: string; decision_id: string; answer_version: number;
  original?: Pick<Decision, 'resolution'>;
  status: 'queued' | 'processing' | 'awaiting_approval' | 'applying' | 'applied' | 'no_change' | 'failed' | 'superseded';
  recorded_at: string; delivered_at?: string | null; acknowledged_at?: string | null; applied_at?: string | null;
  interpretation?: string | null; detail?: string | null; proposal_decision_id?: string | null;
}
export interface Decision {
  publication_error?: string;
  publications?: Record<string, {edit:{source:string; task_id:string; append_step:string}; base_version:number; previous_steps:string[]; git_commit?:string}>;
  id: string; version: number; status: string; effective_risk: string; policy_reason?:string; investigation?:{diagnosis:string;missing_sources?:string[]};
  request: { response_draft_scope?:InstructionScope; response_draft?:string|null; topic?:string|null; intervention?:{source_repair_paths?:string[];action:string;inaccessible_reason:string;expected_result:string;verification?:string};artifacts?:ArtifactRef[]; operation_spec?:{adapter:string;target:string;source_revision:string;arguments:Record<string,string>}; task_id: string; kind: string; question: string; context: string; recommendation: string; recommended_option_id: string | null; options: {id: string; label: string;intervention_response?:InterventionResponse; consequences: string[];proposed_patch?:unknown;requires_replan?:boolean}[]; response_fields?: {id:string;label:string;required:boolean;multiline:boolean;choices:string[]}[]; proposed_patch?: unknown; affected_tasks: string[] };
  resolution: null | {instruction_scope?:InstructionScope;response_mode?:AnswerMode;effects?:''|'auto'|'no_graph_change'|'replan';answered_version?:number|null; text: string; selected_option_id: string | null; actor: string; origin: string; recorded_at: string; advisory: boolean;fields?:Record<string,string>;conditions?:ApprovalCondition[];artifacts?:ArtifactRef[]};
}
export interface DecisionSnapshot { supervisor_responses?: SupervisorResponse[] }
export interface DeliveryStatus{task:string;phase:string;current:boolean;delivered:boolean;acknowledged:boolean;decisions:{id:string;version:number}[];compliance:Record<string,{status:string;evidence:string}>|null}
export interface ApprovalTicket{id:string;status:string;approval_url:string|null;message:string;intent:Record<string,unknown>;result?:unknown}
export interface DecisionSnapshot { reference_directions?:{id:string;version:number;plan_id:string;source:string;task:string;question:string;text:string;advisory:boolean;actor:string;origin:string}[]; artifacts?:EvidenceArtifact[]; pending_approvals?:ApiPendingApproval[];operator_identity?:string;analytics?:{decisions:number;reused_answers:number;planning_attempts:number;awaiting_plan_effects:number;median_human_response_seconds:number|null;by_status:Record<string,number>};similar_requests?:{enabled:boolean;authority:boolean;method?:string;suggestions:{left:string;right:string;score_percent:number;action:string}[]}; approval_broker_available?:boolean;approval_tickets?:ApprovalTicket[]; delivery?:DeliveryStatus[];operations?:{operation_id:string;version:number;state:string;evidence:string}[]; enabled: boolean; policy: DecisionPolicy; decisions: Decision[]; plan: null | {id: string; graph_version: number; decision_epoch: number}; projection_error?: string | null; events: {seq: number; kind: string; payload: unknown}[] }
export const getDecisions = (signal?: AbortSignal) => sendJson<DecisionSnapshot>('/decisions', 'GET', { signal });
export const mutateDecisions = (body: Record<string, unknown>) => sendJson<unknown, Record<string, unknown>>('/decisions', 'POST', {}, body);

export const getTaskDecisionContexts = (task: string) => sendJson<unknown>(`/decisions/contexts/${encodeURIComponent(task)}`, 'GET');

export interface ArtifactRef{id:string;digest:string}
export interface EvidenceArtifact extends ArtifactRef{plan_id?:string;label:string;media_type:string;size:number;recorded_at:string;share_content?:boolean;permission_version?:number;data_hex?:string}
export interface ApprovalCondition{id:string;description:string;task_id?:string;source_path?:string;source_digest?:string}
