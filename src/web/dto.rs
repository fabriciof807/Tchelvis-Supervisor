use crate::assistant::context::AssistantAction;
use crate::tickets::TicketRecord;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStateDto {
    pub repo_name: String,
    pub repo_root: String,
    pub git_branch: String,
    pub projects: Vec<ProjectInfoDto>,
    pub tickets: Vec<TicketRecord>,
    pub loop_runs: Vec<LoopRunRecordDto>,
    pub loops: Vec<LoopDefDto>,
    pub workflows: Vec<WorkflowDefDto>,
    pub roles: Vec<RoleDefDto>,
    pub gate_templates: Vec<GateTemplateDefDto>,
    pub assistant_messages: Vec<AssistantMessageDto>,
    pub pending_actions: Vec<AssistantAction>,
    pub assistant_provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInfoDto {
    pub key: String,
    pub label: String,
    pub is_current: bool,
    pub is_general: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopStageExecutionDto {
    pub stage_id: String,
    pub cycle: u32,
    pub verdict: Option<String>,
    pub outcome: String,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunLogEntryDto {
    pub file: String,
    pub stage: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopRunRecordDto {
    pub run_id: String,
    pub workflow: String,
    pub status: String,
    pub ticket_id: Option<String>,
    pub repo_root: String,
    pub branch: String,
    pub cycle: u32,
    pub max_cycles: u32,
    pub current_stage: Option<String>,
    pub input_md: String,
    pub executions: Vec<LoopStageExecutionDto>,
    pub logs: Vec<RunLogEntryDto>,
    pub report_md: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageDefDto {
    pub id: String,
    pub is_gate: bool,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub checks: Vec<String>,
    pub gate_mode: String,
    pub expect_fail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    pub reads: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writes: Option<String>,
    pub edits: bool,
    pub verdict_gate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_pass: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_retry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationIssueDto {
    pub code: String,
    pub stage_id: Option<String>,
    pub field: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopValidationReportDto {
    pub errors: Vec<ValidationIssueDto>,
    pub warnings: Vec<ValidationIssueDto>,
    pub reachable_stages: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopDefDto {
    pub name: String,
    pub description: String,
    pub max_cycles: u32,
    pub stage_timeout_secs: u64,
    pub stall_secs: u64,
    pub tool_stall_secs: u64,
    pub max_duration_secs: u64,
    pub stages: Vec<StageDefDto>,
    pub origin: String,
    pub path: Option<String>,
    pub raw_toml: String,
    pub validation: LoopValidationReportDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStepDefDto {
    pub id: String,
    pub loop_name: String,
    pub input_kind: String,
    pub prompt: String,
    pub input_file: String,
    pub on_escalate: String,
    pub on_error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunStateDto {
    pub run_id: String,
    pub workflow_name: String,
    pub branch: String,
    pub status: String,
    pub current_step_idx: usize,
    pub step_statuses: BTreeMap<String, String>,
    pub logs: Vec<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefDto {
    pub name: String,
    pub description: String,
    pub path: Option<String>,
    pub steps: Vec<WorkflowStepDefDto>,
    pub run_state: Option<WorkflowRunStateDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy: Option<bool>,
    pub raw_toml: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleDefDto {
    pub name: String,
    pub content: String,
    pub origin: String,
    pub path: Option<String>,
    pub default_provider_model: Option<String>,
    pub has_verdict_marker: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateTemplateDefDto {
    pub name: String,
    pub description: String,
    pub checks: Vec<String>,
    pub gate_mode: String,
    pub writes: Option<String>,
    pub timeout_secs: Option<u64>,
    pub origin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantMessageDto {
    pub id: String,
    pub role: String,
    pub content: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateActionResponse<T> {
    pub message: Option<String>,
    pub state: WorkspaceStateDto,
    #[serde(flatten)]
    pub extra: T,
}
