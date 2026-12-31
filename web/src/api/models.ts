export type ApiErrorCategory =
  | 'Validation'
  | 'Auth'
  | 'Dependency'
  | 'Conflict'
  | 'NotFound'
  | 'Internal';

export interface ApiErrorBody {
  preparation?: ApiPreparationReport;
  code: string;
  category: ApiErrorCategory;
  message: string;
  retryable: boolean;
  recommended_action?: string;
  context?: Record<string, unknown>;
  cause?: string;
}

export interface ApiErrorEnvelope {
  error: ApiErrorBody;
}

export interface ApiHealthResponse {
  status: 'ok' | 'degraded' | 'unhealthy';
  version?: string;
  build_sha?: string;
  build_version?: string;
  uptime_seconds?: number;
  db_ok?: boolean;
  project_root?: string;
}

export type ApiClientKind = 'Tui' | 'Web' | 'Cli';
export type ApiProcessKind = 'Coordinator' | 'Supervisor' | 'WebServer' | 'TerminalSession' | 'Project';
export type ApiOwnershipStatus = 'owner' | 'viewer' | 'unregistered';

export interface ApiClientIdentity {
  client_id: string;
  kind: ApiClientKind;
  connected_at: string;
  last_heartbeat: string;
}

export interface ApiProcessHandle {
  kind: ApiProcessKind;
  project_root: string;
  pid: number | null;
}

export interface ApiTakeoverRequest {
  request_id: string;
  requester: ApiClientIdentity;
  requested_at: string;
}

export interface ApiOwnershipRecord {
  process: ApiProcessHandle;
  owner: ApiClientIdentity | null;
  viewers: ApiClientIdentity[];
  takeover_request: ApiTakeoverRequest | null;
  started_at: string;
}

export interface ApiOwnershipClaimResponse {
  status: ApiOwnershipStatus;
}

export interface ApiTakeoverRequestResponse {
  request_id: string;
}

export interface ApiGitCommit {
  sha: string;
  short_sha: string;
  subject: string;
  author: string;
  timestamp: number;
  parent_shas: string[];
  branch_refs: string[];
  task_id?: string;
}

export interface ApiGitGraphResponse {
  commits: ApiGitCommit[];
  branches: string[];
  head: string;
}

export interface GitCommit {
  sha: string;
  shortSha: string;
  subject: string;
  author: string;
  timestamp: number;
  parentShas: string[];
  branchRefs: string[];
  taskId?: string;
}

export interface GitGraphResponse {
  commits: GitCommit[];
  branches: string[];
  head: string;
}

export interface ApiThrottledToolStatus {
  tool_id: string;
  throttled_until: string;
  consecutive_count: number;
}

export interface ApiFailureReport {
  message: string;
  task_id: string | null;
  phase: string | null;
  source: string;
  blocking: boolean;
  event_type: string | null;
  kind: string;
  suggested_fixes: string[];
}

export interface ApiCoordinatorRunHistoryItem {
  supervisor?: ApiCoordinatorRunSummary['supervisor'];
  run_id: string;
  status: string;
  started_at: string;
  stopped_at: string | null;
  stop_reason: string | null;
}

interface ResumeRefusal {
  job_id: string;
  plan_id: string;
  task_id: string;
  impact: 'coordinator' | 'worker';
  reason: string;
}

export interface ApiResumeBlocker extends ResumeRefusal {
  run_id: string;
  epoch: number;
  needs_review: boolean;
}

export interface ApiUnlinkedResume extends ResumeRefusal {
  status: string;
  checked_at?: string | null;
  checkpoint_id?: string | null;
}

export interface ApiCoordinatorRunSummary {
  plan_id?: string | null;
  epoch?: number;
  resume_blocker?: ApiResumeBlocker | null;
  unlinked_responses?: ApiUnlinkedResume[];
  phase?: string | null;
  diagnostic_delivery?: { report_path: string; report_digest: string; completed: boolean; feature_accepted: boolean; release_authorized: boolean; unverified_decisions: string[] } | null;
  run_id: string;
  status: string;
  severity: 'info' | 'success' | 'warning' | 'error';
  headline: string;
  cause: string;
  task_id: string | null;
  error_code: string | null;
  occurred_at: string;
  next_action: string;
  supervisor?: { status: string; diagnosis: string; task_ids?: string[]; outcome?: string | null; next_action?: string | null };
  dependent_task_ids: string[];
  repeated_count: number;
  recent_runs: ApiCoordinatorRunHistoryItem[];
  /** Preconditions the blocked root task reported as unsatisfied (E903). */
  unmet_preconditions?: string[];
  /** Paths named by a precondition that the root task may not change: the fix belongs to another module. */
  out_of_scope_paths?: string[];
}

export interface ApiCoordinatorStatus {
  running?: boolean;
  /** A supervisor process is alive for this project. */
  supervisor_running?: boolean;
  total: number;
  todo: number;
  active: number;
  blocked: number;
  merged: number;
  paused: boolean;
  pause_reason: string | null;
  pause_task_id: string | null;
  pause_phase: string | null;
  latest_error: string | null;
  failure_report: ApiFailureReport | null;
  throttled_tools?: ApiThrottledToolStatus[];
  effective_max_parallel?: number;
  /** Status of the most recent run: "stopped", "crashed", "force_stopping", "running", ... */
  last_run_status?: string;
  /** Human-readable reason the most recent run stopped. */
  last_run_stop_reason?: string;
  /** Durable, run-scoped result used by CLI, TUI and Web. */
  last_run_summary?: ApiCoordinatorRunSummary;
  /** Human approval gates waiting (or rejected) with everything needed to decide. */
  pending_approvals?: ApiPendingApproval[];
}

export type ApiApprovalDecision = 'approved' | 'rejected' | 'changes_requested';

/** One recorded human decision on an approval gate. */
export interface ApiApprovalRecord {
  decision: ApiApprovalDecision;
  role: string;
  actor: string;
  revision?: string;
  evidence?: string;
  reason?: string;
  recorded_at: string;
}

/** A `human_approval` gate and the full explanation of the question it asks. */
export interface ApiPendingApproval {
  task_id: string;
  title: string | null;
  state: string;
  status: string;
  subject_task: string;
  subject_revision: string | null;
  description: string | null;
  risks: string[];
  approval_trigger: string | null;
  governance_ref: string | null;
  /** "ROLE 1/1, ROLE2 0/1" */
  required: string;
  missing_roles: string[];
  evidence_type: string | null;
  note: string | null;
  diff_stat: string | null;
  approve_command: string;
  question: string;
  /** True while the gate needs a decision now. */
  awaiting_decision: boolean;
  /** Whether project policy allows opening this approval without operator input. */
  auto_prompt: boolean;
  subject_title: string | null;
  subject_objective: string | null;
  subject_description: string | null;
  subject_result: string | null;
  subject_acceptance_criteria: string[];
  required_roles: string[];
  quorum: string;
  evidence_required: boolean;
  expires_after_days: number | null;
  invalidate_on_subject_change: boolean;
  decisions: ApiApprovalRecord[];
  unblocks: string[];
}

export interface ApiApprovalsResponse {
  decision_trust_mode?: string;
  pending_approvals: ApiPendingApproval[];
  /** Identity decisions are recorded under when none is given. */
  default_actor: string;
}

export interface ApiGateDecisionRequest {
  decision: ApiApprovalDecision;
  role: string;
  revision?: string;
  evidence?: string;
  reason?: string;
  actor?: string;
}

export interface ApiGateDecisionResult {
  gate_decision: string;
  pending_approvals: ApiPendingApproval[];
}

export interface ApiSelectedTask {
  id: string;
  title: string;
  tool: string;
  base_branch: string;
}

export interface ApiToolCooldownEntry {
  tool_id: string;
  throttled_until: number;
  remaining_seconds: number;
  backoff_seconds: number;
}

export interface ApiSyncReport {
  reference_branch: string;
  outcome: 'success' | 'partial' | 'failed';
  branches: {
    branch: string;
    status: 'merged' | 'conflict' | 'base_moved' | 'merge_failed' | 'skipped_task_state' | 'skipped_no_task_tags';
    paths: string[];
    discovered_task_ids: string[];
    merged_task_ids: string[];
    detail: string | null;
  }[];
}

export interface ApiCoordinatorCommandResult {
  sync_report?: ApiSyncReport;
  sync_message?: string;
  status?: ApiCoordinatorStatus;
  resumed?: boolean;
  resume_message?: string;
  aggregated_performer_logs?: number;
  runtime_status?: string;
  exported_events_path?: string;
  removed_worktrees?: number;
  selected_task?: ApiSelectedTask;
  tool_cooldowns?: ApiToolCooldownEntry[];
}

export type ApiCoordinatorAction =
  | 'run'
  | 'stop'
  | 'resume'
  | 'dispatch'
  | 'advance'
  | 'reconcile'
  | 'unlock'
  | 'cleanup'
  | 'sync'
  | 'audit-prd';

export type ApiEventStreamName = 'coordinator_event' | 'heartbeat';

export interface ApiEventPayload {
  schema_version: string;
  event_id: string;
  seq: number;
  ingest_cursor?: number;
  ts: string;
  source: string;
  type: string;
  status: string;
  [key: string]: unknown;
}

export interface ApiEventStreamMessage {
  stream: ApiEventStreamName;
  eventId: string | null;
  receivedAt: string;
  payload: ApiEventPayload;
}

export type JsonValue =
  | string
  | number
  | boolean
  | null
  | JsonValue[]
  | { [key: string]: JsonValue };

export type ApiWebAssetsMode = 'dist' | 'embedded';

export type ApiScope = 'project' | 'user';

export type ApiPlannedOpKind = 'write' | 'merge' | 'delete' | 'mkdir' | 'other';

export type ApiCheckSeverity = 'error' | 'warning';

export type ApiDoctorCheckKind = 'which' | 'path_exists' | 'custom';

export interface SupervisorConfig {
  tool: string | null;
  model: string | null;
  effort: string | null;
  repair_enabled: boolean;
  tests_enabled: boolean;
  ai_verification_enabled: boolean;
  auto_restart: boolean;
  validation_commands: string[];
  retain_repair_branches?: boolean;
  intervention_timeout_seconds: number;
  validation_timeout_seconds: number;
  max_repair_rounds: number;
  max_restart_attempts: number;
  watchdog_interval_seconds: number;
  log_analysis_window_seconds: number;
  report_output_path: string;
  crash_debounce_checks: number;
  events_log_path: string;
}
export interface SupervisorField {
  key: keyof SupervisorConfig;
  label: string;
  kind: 'optional' | 'number' | 'bool' | 'commands' | 'path';
  help: string;
}

export interface ApiConfigResponse {
  revision: string;
  supervisor?: SupervisorConfig;
  supervisorFields?: SupervisorField[];
  supervisorReadiness?: string[];
  version: string | null;
  enabledTools: string[];
  toolConfig: Record<string, JsonValue>;
  toolSettings: Record<string, JsonValue>;
  standardsPath: string | null;
  standardsInline: Record<string, string>;
  selectedSkills: string[];
  mandatorySkills: string[];
  selectedAgents: string[];
  selectedMcp: string[];
  quiet: boolean;
  debug: boolean;
  offline: boolean;
  webPort: number | null;
  webAssets: ApiWebAssetsMode | null;
  ralphEnabled: boolean | null;
  ralphIterationsDefault: number | null;
  ralphBranchName: string | null;
  ralphStopOnFailure: boolean | null;
  coordinatorTool: string | null;
  referenceBranch: string | null;
  prdFile: string | null;
  taskRegistryFile: string | null;
  toolPriority: string[];
  maxParallelPerTool: Record<string, number>;
  toolSpecializations: Record<string, string[]>;
  maxDispatch: number | null;
  maxParallel: number | null;
  timeoutSeconds: number | null;
  phaseRunnerMaxAttempts: number | null;
  logFlushLines: number | null;
  logFlushMs: number | null;
  mirrorJsonDebounceMs: number | null;
  staleClaimedSeconds: number | null;
  staleInProgressSeconds: number | null;
  staleChangesRequestedSeconds: number | null;
  staleAction: string | null;
  storageMode: string | null;
  mergeAiFix: boolean | null;
  mergeJobTimeoutSeconds: number | null;
  mergeHookTimeoutSeconds: number | null;
  ghostHeartbeatGraceSeconds: number | null;
  dispatchCooldownSeconds: number | null;
  jsonCompat: boolean | null;
  legacyJsonFallback: boolean | null;
  errorCodeRetryList: string | null;
  errorCodeRetryMax: number | null;
  cutoverGateWindowEvents: number | null;
  cutoverGateMaxBlockedRatio: number | null;
  cutoverGateMaxStaleRatio: number | null;
  rateLimitBackoffBaseSeconds: number | null;
  rateLimitBackoffMaxSeconds: number | null;
  rateLimitFallbackEnabled: boolean | null;
  rateLimitThrottleParallel: boolean | null;
  forceKillGraceSeconds: number | null;
  safetyPolicy?: string | null;
  destructiveActions?: string | null;
  maxReviewCycles?: number | null;
  requirementsDetected: boolean;
  managedEnvironmentWarnings: string[];
}

export interface ApiConfigUpdateRequest {
  revision: string;
  supervisor?: SupervisorConfig;
  version?: string | null;
  enabledTools?: string[];
  toolConfig?: Record<string, JsonValue>;
  toolSettings?: Record<string, JsonValue>;
  standardsPath?: string | null;
  standardsInline?: Record<string, string>;
  selectedSkills?: string[];
  selectedAgents?: string[];
  selectedMcp?: string[];
  quiet?: boolean;
  debug?: boolean;
  offline?: boolean;
  webPort?: number | null;
  webAssets?: ApiWebAssetsMode | null;
  ralphEnabled?: boolean | null;
  ralphIterationsDefault?: number | null;
  ralphBranchName?: string | null;
  ralphStopOnFailure?: boolean | null;
  coordinatorTool?: string | null;
  referenceBranch?: string | null;
  prdFile?: string | null;
  taskRegistryFile?: string | null;
  toolPriority?: string[];
  maxParallelPerTool?: Record<string, number>;
  toolSpecializations?: Record<string, string[]>;
  maxDispatch?: number | null;
  maxParallel?: number | null;
  timeoutSeconds?: number | null;
  phaseRunnerMaxAttempts?: number | null;
  logFlushLines?: number | null;
  logFlushMs?: number | null;
  mirrorJsonDebounceMs?: number | null;
  staleClaimedSeconds?: number | null;
  staleInProgressSeconds?: number | null;
  staleChangesRequestedSeconds?: number | null;
  staleAction?: string | null;
  storageMode?: string | null;
  mergeAiFix?: boolean | null;
  mergeJobTimeoutSeconds?: number | null;
  mergeHookTimeoutSeconds?: number | null;
  ghostHeartbeatGraceSeconds?: number | null;
  dispatchCooldownSeconds?: number | null;
  jsonCompat?: boolean | null;
  legacyJsonFallback?: boolean | null;
  errorCodeRetryList?: string | null;
  errorCodeRetryMax?: number | null;
  cutoverGateWindowEvents?: number | null;
  cutoverGateMaxBlockedRatio?: number | null;
  cutoverGateMaxStaleRatio?: number | null;
  rateLimitBackoffBaseSeconds?: number | null;
  rateLimitBackoffMaxSeconds?: number | null;
  rateLimitFallbackEnabled?: boolean | null;
  rateLimitThrottleParallel?: boolean | null;
  forceKillGraceSeconds?: number | null;
  safetyPolicy?: string | null;
  destructiveActions?: string | null;
  maxReviewCycles?: number | null;
}

export interface ApiToolInstallDescriptor {
  confirmMessage: string;
}

export type ApiToolActionKind =
  | { action: 'openMcp'; targetPointer: string }
  | { action: 'openSkills'; targetPointer: string }
  | { action: 'openAgents'; targetPointer: string }
  | { action: 'custom'; target: string };

export type ApiToolFieldKind =
  | { type: 'bool' }
  | { type: 'enum'; options: string[] }
  | { type: 'text' }
  | { type: 'number' }
  | { type: 'array' }
  | { type: 'action'; action: ApiToolActionKind };

export type ApiToolFieldDefault =
  | { type: 'bool'; value: boolean }
  | { type: 'text'; value: string }
  | { type: 'enum'; value: string }
  | { type: 'number'; value: number }
  | { type: 'array'; value: string[] };

export interface ApiToolField {
  id: string;
  label: string;
  help: string;
  path: string;
  kind: ApiToolFieldKind;
  default?: ApiToolFieldDefault | null;
}

export interface ApiToolDescriptor {
  id: string;
  title: string;
  description: string;
  fields: ApiToolField[];
  install?: ApiToolInstallDescriptor | null;
}

export interface ApiStandardsPreviewRequest {
  standardsPath: string | null;
  standardsInline: Record<string, string>;
}

export interface ApiStandardsPreviewCard {
  id: string;
  title: string;
  content: string;
}

export interface ApiStandardsPreviewResponse {
  cards: ApiStandardsPreviewCard[];
}

export interface ApiPrdTask {
  id: string;
  title: string | null;
  priority: string | null;
  category: string | null;
  scope: string | null;
  baseBranch: string | null;
  coordinatorTool: string | null;
  description: string | null;
  objective: string | null;
  result: string | null;
  dependencies: string[];
  exclusiveResources: string[];
  steps: string[];
  notes: string | null;
  metadata: Record<string, JsonValue>;
}

export interface ApiPrdResponse {
  graphVersion?: number;
  tasks: ApiPrdTask[];
  metadata: Record<string, JsonValue>;
}

export interface ApiPrdUpdateRequest {
  graphVersion?: number;
  tasks: ApiPrdTask[];
  metadata: Record<string, JsonValue>;
}

export interface ApiPlanRequest {
  preparationInputs?: ApiPreparationInputs;
  scope?: ApiScope | null;
  tools?: string[];
  worktrees?: string[];
  allowUserScope?: boolean | null;
  offline?: boolean | null;
  includeDiff?: boolean | null;
  explain?: boolean | null;
}

export type ApiRiskLevel = 'safe' | 'caution' | 'dangerous';

export interface ApiPlanSummary {
  totalActions: number;
  filesWrite: number;
  filesMerge: number;
  consentRequired: number;
  backupRequired: number;
  backupPath: string;
}

export interface ApiPlanFile {
  path: string;
  kind: ApiPlannedOpKind;
  scope: ApiScope;
  consentRequired: boolean;
  backupRequired: boolean;
  setExecutable: boolean;
  riskLevel: ApiRiskLevel;
  contentPreview: string | null;
  explain: string | null;
}

export interface ApiPlanDiff {
  path: string;
  diffKind: string;
  diff: string | null;
  diffTruncated: boolean;
}

export interface ApiPlanRisk {
  level: ApiRiskLevel;
  message: string;
}

export interface ApiPlanConsent {
  id: string;
  scope: ApiScope;
  classification: ApiRiskLevel;
  message: string;
  paths: string[];
}

export interface ApiPlanResponse {
  preparation?: {steps: string[]; network: boolean};
  planRevision?: string;
  summary: ApiPlanSummary;
  files: ApiPlanFile[];
  diffs: ApiPlanDiff[];
  risks: ApiPlanRisk[];
  consents: ApiPlanConsent[];
}

export interface ApiApplyRequest {
  progressToken?: string;
  preparationInputs?: ApiPreparationInputs;
  planRevision?: string;
  scope?: ApiScope | null;
  tools?: string[];
  allowUserScope?: boolean | null;
  dryRun: boolean;
  confirmed?: boolean | null;
  /** Compatibility input; normalized to confirmed by the API client. */
  yes?: boolean | null;
}

export interface ApiPreparationInputs {
  accept_degraded?: boolean;
  semantic_suite?: unknown;
  semantic_approval?: {report_id: string; checksum: string};
}
export interface ApiPreparationReport {
  progress_token?: string;
  accepted_degraded?: boolean;
  warnings?: string[];
  output_kind?: string | null;
  run_id?: string;
  current?: string | null;
  live_output?: string | null;
  revision: string;
  status: string;
  completed: string[];
  error: string | null;
  question: {kind: string; message: string; data: Record<string, unknown>} | null;
}

export interface ApiApplyResult {
  path: string;
  kind: ApiPlannedOpKind;
  success: boolean;
  message: string | null;
  backupLocation: string | null;
}

export interface ApiApplyResponse {
  preparation?: ApiPreparationReport;
  dryRun: boolean;
  appliedActions: number;
  changedFiles: number;
  backupLocations: string[];
  results: ApiApplyResult[];
  warnings: string[];
}

export type ApiTerminalType = 'project' | 'worktree';

export interface ApiTerminalCreateRequest {
  terminalType: ApiTerminalType;
  worktreeId?: string | null;
}

export interface ApiTerminalSessionCreated {
  sessionId: string;
  terminalType: ApiTerminalType;
  path: string;
  worktreeId?: string | null;
}

export interface ApiWorktree {
  id: string;
  slug: string | null;
  branch: string | null;
  tool: string | null;
  status: string | null;
  path: string;
  baseBranch: string | null;
  head: string | null;
  scope: string | null;
  feature: string | null;
  locked: boolean;
  prunable: boolean;
  sessionLabel: string | null;
}

export interface ApiWorktreeCreateRequest {
  slug: string;
  tool: string;
  count: number;
  base: string;
  scope?: string | null;
  feature?: string | null;
  skipApply?: boolean | null;
  allowUserScope?: boolean | null;
}

export interface ApiRegistryTaskWorktree {
  worktreePath: string | null;
  branch: string | null;
  baseBranch: string | null;
  lastCommit: string | null;
  sessionId: string | null;
}

export interface ApiRegistryEvent {
  eventId: string | null;
  eventType: string;
  ts: string | null;
  status: string | null;
  severity: string | null;
  message: string | null;
}

export interface ApiRegistryTask {
  revision?: string;
  startedAt?: string | null;
  phaseStartedAt?: string | null;
  model?: string | null;
  effort?: string | null;
  id: string;
  title: string | null;
  priority: string | null;
  state: string;
  tool: string | null;
  reviewSummary?: string | null;
  attempts: number | null;
  heartbeat: string | null;
  delayedUntil: string | null;
  currentPhase: string | null;
  lastError: string | null;
  lastErrorCode: string | null;
  checkpointPrelaunch?: boolean;
  retryBlockReason?: string | null;
  retainedAttempt?: string | null;
  resultExplanation: string | null;
  gateVerdict?: string | null;
  gateRequiredVerdict?: string | null;
  externalBlockReason?: string | null;
  externalBlockClearsWhen?: string | null;
  externalBlockTrackingId?: string | null;
  externalBlockSource?: string | null;
  description: string | null;
  objective: string | null;
  result: string | null;
  dependencies: string[];
  exclusiveResources: string[];
  steps: string[];
  notes: string | null;
  assignee: JsonValue | null;
  worktree: ApiRegistryTaskWorktree | null;
  events: ApiRegistryEvent[];
  updatedAt: string | null;
}

export type ApiRegistryTaskAction = { expectedRevision: string } & (
  | {
      kind: 'requeue';
      justification?: string | null;
    }
  | {
      kind: 'abandon';
      justification?: string | null;
    }
  | {
      kind: 'reassign';
      tool: string;
      justification: string;
    }
);

export interface ApiLogFile {
  path: string;
  size: number;
  modified: string | null;
}

export interface ApiLogContent {
  path: string;
  lines: string[];
  total: number;
}

export interface ApiDoctorIssue {
  name: string;
  toolId: string | null;
  target: string;
  severity: ApiCheckSeverity;
  kind: ApiDoctorCheckKind;
  status: string;
  message: string | null;
}

/** Structured diagnostic finding from extended checks (spec §14.2). */
export interface ApiDiagnosticFinding {
  /** Stable MACC code, e.g. `MACC-GIT-IDENTITY-MISSING`. */
  id: string;
  title: string;
  /** `"ok"` | `"info"` | `"warning"` | `"error"` */
  severity: string;
  /** `"git"` | `"coordinator"` | `"tools"` | `"tasks"` | `"worktrees"` | `"project"` */
  category: string;
  /** Why this matters — shown in the issue card "Why it matters" section. */
  message: string;
  /** Exact command(s) to run. Shown in the "Fix" section of the issue card. */
  recommendedAction?: string;
  fixAvailable: boolean;
}

export interface ApiDoctorReport {
  healthScore: number;
  issuesBySeverity: Record<string, number>;
  issues: ApiDoctorIssue[];
  /** Extended diagnostic findings with stable codes and recommended actions. */
  findings?: ApiDiagnosticFinding[];
  /** True when no blocking (error-severity) findings exist. */
  ready?: boolean;
}

export interface ApiBackup {
  id: string;
  timestamp: string;
  files: number;
  entries: ApiBackupFile[];
  totalSize: number;
  path: string;
  userScope: boolean;
}

export interface ApiBackupFile {
  path: string;
  size: number;
}

export interface ApiRestoreRequest {
  confirmed: boolean;
}

export interface ApiBackupRestoreResult {
  status: string;
  message: string;
  backupId: string;
  restoreBackupId: string;
  restoredFiles: number;
}

export interface ApiActionResult {
  status?: string;
  message?: string;
  [key: string]: JsonValue | undefined;
}

export interface ApiTrustSummary {
  state: 'trusted' | 'caution' | 'risky' | 'blocked';
  local_only: boolean;
  terminal_enabled: boolean;
  user_level_writes: number;
  backups_ready: boolean;
  catalog_pinned: boolean;
  secrets_redacted: boolean;
  server_exposure: string;
  allowed_roots: string[];
  audit_log: string;
}

// ── Shared runtime snapshot (spec §6.3) ──────────────────────────────────────

export interface ApiQueueSummary {
  todo: number;
  ready: number;
  claimed: number;
  in_progress: number;
  testing: number;
  reviewing: number;
  changes_requested: number;
  blocked: number;
  blocked_breakdown?: ApiBlockedBreakdown | null;
  merged: number;
  failed: number;
  total: number;
}

/** Disjoint groups of blocked registry tasks; excludes supervisor activity. */
export interface ApiBlockedBreakdown {
  roots: number;
  external_waits: number;
  dependents: number;
}

export interface ApiWorkerRuntime {
  started_at?: string | null;
  phase_started_at?: string | null;
  id: string;
  worktree_path: string;
  tool: string;
  task_id: string | null;
  branch: string | null;
  phase: string | null;
  runtime_status: string;
  last_heartbeat: string | null;
  retry_count: number;
  delayed_until: string | null;
}

export interface ApiToolThrottleStatus {
  tool: string;
  reason: string;
  error_code: string;
  retryable: boolean;
  delayed_until: string | null;
  backoff_seconds: number;
  effective_parallelism_delta: number;
}

export interface ApiRuntimeEvent {
  ts: string | null;
  event_type: string;
  task_id: string | null;
  phase: string | null;
  status: string | null;
  message: string | null;
}

/** The supervisor's intervention. Not a worker or a coordinator task. */
export interface ApiSupervisorLive {
  kind?: 'repair' | 'response';
  job_id?: string | null;
  plan_id?: string | null;
  spawned_at?: string | null;
  prompt_delivered_at?: string | null;
  last_heartbeat?: string | null;
  model?: string | null;
  effort?: string | null;
  running: boolean;
  active: boolean;
  status: string;
  attempt: number;
  incident_id: string;
  task_ids: string[];
  tool: string | null;
  activity: string | null;
  started_at: string | null;
  phase_started_at: string | null;
  diagnosis: string | null;
  reason: string | null;
  next_action: string | null;
  target_branch: string | null;
  worktree: string | null;
  cleanup_notice?: string | null;
  log_dir: string | null;
  findings: string[];
}

export interface ApiRuntimeSnapshot {
  generated_at: string;
  project: { name: string; root: string; config_version: string | null };
  coordinator: { running: boolean; paused: boolean; pause_reason: string | null };
  queue: ApiQueueSummary;
  workers: ApiWorkerRuntime[];
  throttled_tools: ApiToolThrottleStatus[];
  recent_events: ApiRuntimeEvent[];
  git: { current_branch: string | null; clean: boolean; worktrees_count: number };
  diagnostics: { issues_count: number; warnings_count: number; critical_count: number };
  active_runs: Array<{ id: string; skill_id: string; status: string; started_at: string }>;
  supervisor?: ApiSupervisorLive | null;
  /** PRD file the coordinator is working through, with its PRD queue position. */
  prd?: ApiCurrentPrd | null;
}

export interface ApiCurrentPrd {
  retained_positions?: number[];
  path: string;
  name: string;
  position: number;
  total: number;
  completed: boolean;
}

export interface ApiSkillItem {
  id: string;
  title: string;
  kind: string;
  risk: string;
  description: string;
}

// ── Catalog skills lifecycle (spec §15) ───────────────────────────────────────

/** A skill available from configured catalogs. */
export interface ApiSkillAvailability {
  state: 'available' | 'unavailable' | 'unknown';
  reason: string;
  checked_at: number;
  stale: boolean;
  last_error?: string;
}

export interface ApiCatalogSkillEntry {
  availability?: ApiSkillAvailability;
  id: string;
  name: string;
  description: string;
  tags: string[];
  tools: string[];
  recommended_ref: string | null;
  risk: string | null;
  requires_mcp: boolean;
  writes_user_level_config: boolean;
  mandatory: boolean;
  category: string | null;
  targets: Record<string, string[]>;
  source: {
    kind: string;
    url: string;
    ref: string;
    checksum: string | null;
  };
}

/** An MCP server available from configured catalogs. */
export interface ApiCatalogMcpEntry {
  id: string;
  name: string;
  description: string;
  tags: string[];
  selector: {
    subpath: string;
  };
  source: {
    kind: string;
    url: string;
    ref: string;
    checksum: string | null;
  };
}

/** Status of an installed catalog skill. */
export interface ApiCatalogSkillStatus {
  id: string;
  tool: string;
  kind: string; // SkillStatusKind
  source_url: string | null;
  requested_ref: string | null;
  resolved_ref: string | null;
  pinned: boolean;
  warnings: string[];
  installed_files: string[];
}

/** Single entry in the skills lockfile. */
export interface ApiSkillLockEntry {
  id: string;
  tool: string;
  source: {
    kind: string;
    url: string | null;
    requested_ref: string | null;
    resolved_ref: string | null;
    checksum: string | null;
    subpath: string;
    pinned: boolean;
  };
  package: {
    manifest_path: string | null;
    manifest_digest: string | null;
    id: string;
    version: string | null;
  };
  cache: { cache_key: string };
  installed: {
    at: string;
    targets: Array<{ src: string; dest: string; digest: string | null; owner: string }>;
  };
}

/** Drift / verification finding. */
export interface ApiVerifyFinding {
  skill_id: string;
  tool: string;
  kind: string;
  message: string;
}

export interface CoordinatorLaunchReview {
  revision: string; project: string; taskSource: string; queue: string[];
  referenceBranch: string; tools: string[]; maxParallel: number; maxDispatch: number;
  needsBranchCreation: boolean; branchSources: string[]; dirtyReference: boolean;
  warnings: string[]; blockers: string[];
}
export interface CoordinatorLaunchDecision {
  confirmed: boolean; revision: string; supervisor: boolean;
  createFrom: string | null; allowDirtyReference: boolean;
}

export interface PrdQueueReview {
  revision: string;
  previous: { path: string }[];
  proposed: { path: string }[];
  completed: number;
  changes: string[];
  automatic: boolean;
  explanation: string;
}
