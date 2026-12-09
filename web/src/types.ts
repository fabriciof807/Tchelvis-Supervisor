export type TicketStatus =
  | 'backlog'
  | 'ready'
  | 'running'
  | 'needs_decision'
  | 'failed'
  | 'done'
  | 'merged'
  | 'cancelled';

export const MANUAL_STATUS_TARGETS: TicketStatus[] = [
  'backlog',
  'ready',
  'needs_decision',
  'done',
  'cancelled',
];

export interface TicketRecord {
  id: string;
  repo_root: string;
  feature: string;
  title: string;
  status: TicketStatus;
  blocked_by: string[];
  files: string[];
  workflow: string | null;
  gate_cmds: string[];
  priority: string;
  source_path: string | null;
  briefing_md: string;
  summary_md: string | null;
  active_loop_run_id: string | null;
  last_cycle: number | null;
  last_stage: string | null;
  last_verdict: string | null;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface LoopStageExecution {
  stage_id: string;
  cycle: number;
  verdict: string | null;
  outcome: 'PASS' | 'RETRY' | 'FAIL' | 'RUNNING' | 'CANCELLED' | 'ERROR';
  duration_ms: number;
  summary: string;
  error?: string;
}

export interface RunLogEntry {
  file: string;
  stage: string;
  content: string;
}

export interface LoopRunRecord {
  run_id: string;
  workflow: string;
  status: 'RUNNING' | 'PASS' | 'ERROR' | 'ESCALATE' | 'CANCELLED';
  ticket_id: string | null;
  repo_root: string;
  branch: string;
  cycle: number;
  max_cycles: number;
  current_stage: string | null;
  input_md: string;
  executions: LoopStageExecution[];
  logs: RunLogEntry[];
  report_md: string | null;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface StageDef {
  id: string;
  is_gate: boolean;
  role: string;
  provider?: string;
  model?: string;
  command?: string;
  checks: string[];
  gate_mode: 'fail_fast' | 'run_all';
  expect_fail: boolean;
  timeout_secs?: number;
  reads: string[];
  writes?: string;
  edits: boolean;
  verdict_gate: boolean;
  next?: string;
  on_pass?: string;
  on_retry?: string;
  on_fail?: string;
}

export interface ValidationIssue {
  code: string;
  stage_id: string | null;
  field: string | null;
  message: string;
}

export interface LoopValidationReport {
  errors: ValidationIssue[];
  warnings: ValidationIssue[];
  reachable_stages: number;
}

export interface LoopDef {
  name: string;
  description: string;
  max_cycles: number;
  stage_timeout_secs: number;
  stall_secs: number;
  tool_stall_secs: number;
  max_duration_secs: number;
  stages: StageDef[];
  origin: 'project' | 'preset';
  path: string | null;
  raw_toml: string;
  validation: LoopValidationReport;
}

export type FailurePolicy = 'pause' | 'continue' | 'abort';

export interface WorkflowStepDef {
  id: string;
  loop_name: string;
  input_kind: 'prompt' | 'input_file';
  prompt: string;
  input_file: string;
  on_escalate: FailurePolicy;
  on_error: FailurePolicy;
}

export type StepOutcomeStatus =
  | 'pending'
  | 'running'
  | 'pass'
  | 'error'
  | 'escalate'
  | 'cancelled'
  | 'skipped';

export interface WorkflowRunState {
  run_id: string;
  workflow_name: string;
  branch: string;
  status: 'Running' | 'Paused' | 'Completed' | 'Aborted' | 'Cancelled';
  current_step_idx: number;
  step_statuses: Record<string, StepOutcomeStatus>;
  logs: string[];
  updated_at_ms: number;
}

export interface WorkflowDef {
  name: string;
  description: string;
  path: string | null;
  steps: WorkflowStepDef[];
  run_state: WorkflowRunState | null;
  legacy?: boolean;
  raw_toml: string;
}

export interface RoleDef {
  name: string;
  content: string;
  origin: 'project' | 'built-in';
  path: string | null;
  default_provider_model: string | null;
  has_verdict_marker: boolean;
}

export interface GateTemplateDef {
  name: string;
  description: string;
  checks: string[];
  gate_mode: 'fail_fast' | 'run_all';
  writes: string | null;
  timeout_secs: number | null;
  origin: 'project' | 'built-in';
}

export interface CreateTicketAction {
  action: 'create_ticket';
  id?: string;
  feature: string;
  title: string;
  status?: TicketStatus;
  workflow?: string;
  blocked_by?: string[];
  briefing_md?: string;
}

export interface UpdateTicketAction {
  action: 'update_ticket';
  id: string;
  status?: TicketStatus;
  summary_md?: string;
}

export type AssistantAction = CreateTicketAction | UpdateTicketAction;

export interface AssistantMessage {
  id: string;
  role: 'user' | 'assistant' | 'system';
  content: string;
  timestamp_ms: number;
}

export interface ProjectInfo {
  key: string;
  label: string;
  is_current: boolean;
  is_general: boolean;
}

export interface WorkspaceState {
  repo_name: string;
  repo_root: string;
  git_branch: string;
  projects: ProjectInfo[];
  tickets: TicketRecord[];
  loop_runs: LoopRunRecord[];
  loops: LoopDef[];
  workflows: WorkflowDef[];
  roles: RoleDef[];
  gate_templates: GateTemplateDef[];
  assistant_messages: AssistantMessage[];
  pending_actions: AssistantAction[];
  assistant_provider: string;
}

export type TopTab = 'board' | 'workflows' | 'assistant';
export type WorkflowSubTab = 'workflows' | 'loops' | 'blocks';
export type ThemeName = 'default' | 'kanagawa' | 'gruvbox';
