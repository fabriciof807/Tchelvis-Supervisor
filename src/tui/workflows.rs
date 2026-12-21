use crate::loops::layout::{load_project_models_with_fallback, read_loops_dir_ext, LoopsRoots};
use crate::loops::models::write_default_in_toml_file;
use crate::loops::pipeline::{
    is_run_interrupted, load_pipeline_state, parse_pipeline_toml, process_alive, FailurePolicy,
    PipelineDefinition, StepInput, StepOutcomeStatus, WorkflowRunState, WorkflowRunStatus,
    MAX_PIPELINE_NAME_LEN,
};
use crate::loops::workflow::{
    is_valid_slug, parse_gate_template, parse_model_choice, parse_workflow_unresolved,
    serialize_gate_template, validate_loop_for_tui, GateMode, GateTemplate, LoopValidationReport,
    Provider, UnresolvedStage, UnresolvedWorkflow, ValidationIssue, DEFAULT_ROLES,
    PRESET_WORKFLOWS,
};
use crate::tui::keys::{self, KeyContext, KeyEntry, KeySection};
use crate::tui::launch::{self, ProcessSpawner, Spawner};
use crate::tui::mouse::{ActionId, HitMap, HitTarget};
use crate::tui::text_input::TextInput;
use crate::tui::theme::Theme;
use anyhow::{bail, Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// Number of loop-level fields that precede the stage fields in the field cursor.
const LOOP_GLOBAL_FIELDS: usize = 7;

pub const TASK_TEMPLATE_4_SECTIONS: &str = "\
## Goal / Symptom

## Hypothesis (optional)

## Definition of Done

## Constraints (what not to change)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkflowSubTab {
    Workflows,
    #[default]
    Loops,
    Blocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusPane {
    #[default]
    LeftList,
    Inspector,
    ValidationLog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    EditingText,
    SelectingOption,
    ConfirmModal,
    TomlModal,
    /// Stage editor / loop settings modal (see `EditorModal`).
    EditorModal,
    /// `[Run Loop]` modal (prompt or input file).
    RunModal,
}

/// Which drill-in modal is open on the Loops sub-tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorModal {
    Stage,
    LoopSettings,
    /// Workflow step fields (Workflows sub-tab).
    Step,
}

/// Run-control actions of the Workflows sub-tab, gated by the last run's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAction {
    Stop,
    Resume,
    Skip,
    Abort,
    Logs,
}

impl RunAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stop => "[x] Stop",
            Self::Resume => "[r] Resume",
            Self::Skip => "[S] Skip",
            Self::Abort => "[A] Abort",
            Self::Logs => "[o] Logs",
        }
    }
}

/// Actions available for a run: `Running` can stop, `Paused` can resume/skip/abort and an
/// interrupted (orphaned `Running`) run can only be aborted.
pub fn run_actions(state: &WorkflowRunState, pid_alive: fn(u32) -> bool) -> Vec<RunAction> {
    let mut out = match state.status {
        WorkflowRunStatus::Running if is_run_interrupted(state, pid_alive) => {
            vec![RunAction::Abort]
        }
        WorkflowRunStatus::Running => vec![RunAction::Stop],
        WorkflowRunStatus::Paused => {
            vec![RunAction::Resume, RunAction::Skip, RunAction::Abort]
        }
        _ => Vec::new(),
    };
    out.push(RunAction::Logs);
    out
}

/// Status icon and label of a run; an orphaned `Running` run shows as interrupted.
fn run_status_display(
    state: &WorkflowRunState,
    pid_alive: fn(u32) -> bool,
    theme: &Theme,
) -> (&'static str, &'static str, ratatui::style::Color) {
    match state.status {
        WorkflowRunStatus::Running if is_run_interrupted(state, pid_alive) => {
            ("◌", "interrupted", theme.warning)
        }
        WorkflowRunStatus::Running => ("●", "running", theme.accent),
        WorkflowRunStatus::Paused => ("!", "paused", theme.warning),
        WorkflowRunStatus::Completed => ("✓", "completed", theme.success),
        WorkflowRunStatus::Aborted => ("✗", "aborted", theme.danger),
        WorkflowRunStatus::Cancelled => ("–", "cancelled", theme.muted),
    }
}

fn step_status_icon(status: StepOutcomeStatus) -> &'static str {
    match status {
        StepOutcomeStatus::Pending => "·",
        StepOutcomeStatus::Running => "●",
        StepOutcomeStatus::Pass => "✓",
        StepOutcomeStatus::Error => "✗",
        StepOutcomeStatus::Escalate => "!",
        StepOutcomeStatus::Cancelled => "–",
        StepOutcomeStatus::Skipped => "»",
    }
}

fn step_field_rows(step: &WorkflowStepDraft) -> Vec<(String, String)> {
    let (kind, text_label, text) = match step.input_kind {
        StepInputKind::Prompt => ("prompt", "prompt", step.prompt.as_str()),
        StepInputKind::InputFile => ("input_file", "input_file", step.input_file.as_str()),
    };
    vec![
        ("id".to_string(), step.id.clone()),
        ("loop".to_string(), step.loop_name.clone()),
        ("input type".to_string(), kind.to_string()),
        (text_label.to_string(), text.replace('\n', " ")),
        (
            "on_escalate".to_string(),
            policy_str(step.on_escalate).to_string(),
        ),
        (
            "on_error".to_string(),
            policy_str(step.on_error).to_string(),
        ),
    ]
}

const POLICY_OPTIONS: [&str; 3] = ["pause", "continue", "abort"];

fn policy_index(p: FailurePolicy) -> usize {
    match p {
        FailurePolicy::Pause => 0,
        FailurePolicy::Continue => 1,
        FailurePolicy::Abort => 2,
    }
}

/// Clickable actions of the Loops sub-tab; each has an equivalent key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopAction {
    /// `-`
    MaxCyclesDec,
    /// `+`
    MaxCyclesInc,
    /// `L`
    AddLlmStage,
    /// `G`
    AddGateStage,
    /// `d`
    RemoveStage,
    /// `v`
    Toml,
    /// Click on a stage card.
    SelectStage(usize),
    /// Click on the header (name/description).
    OpenSettings,
}

const MAX_CYCLES_RANGE: std::ops::RangeInclusive<u32> = 1..=20;
/// Loop fields (indices of `activate_loop_field`) shown in the `Loop settings` modal.
const LOOP_SETTINGS_FIELDS: [usize; 6] = [0, 1, 3, 4, 5, 6];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemOrigin {
    Repo,
    Global,
    Preset,
    BuiltIn,
}

impl ItemOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "projeto",
            Self::Global => "global",
            Self::Preset => "preset",
            Self::BuiltIn => "built-in",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepInputKind {
    #[default]
    Prompt,
    InputFile,
}

#[derive(Debug, Clone)]
pub struct WorkflowStepDraft {
    pub id: String,
    pub loop_name: String,
    pub input_kind: StepInputKind,
    pub prompt: String,
    pub input_file: String,
    pub on_escalate: FailurePolicy,
    pub on_error: FailurePolicy,
}

impl Default for WorkflowStepDraft {
    fn default() -> Self {
        Self {
            id: "step-1".to_string(),
            loop_name: "fast-worker-reviewer".to_string(),
            input_kind: StepInputKind::Prompt,
            prompt: String::new(),
            input_file: String::new(),
            on_escalate: FailurePolicy::Pause,
            on_error: FailurePolicy::Pause,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkflowFileDraft {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub steps: Vec<WorkflowStepDraft>,
    pub dirty: bool,
    pub run_state: Option<WorkflowRunState>,
    /// File in `.loops/workflows/` that only parses as a loop (old layout).
    pub legacy: bool,
}

impl WorkflowFileDraft {
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("name = {}\n", toml_quote(&self.name)));
        if !self.description.trim().is_empty() {
            out.push_str(&format!(
                "description = {}\n",
                toml_quote(&self.description)
            ));
        }
        for step in &self.steps {
            out.push_str("\n[[steps]]\n");
            out.push_str(&format!("id = {}\n", toml_quote(&step.id)));
            out.push_str(&format!("loop = {}\n", toml_quote(&step.loop_name)));
            match step.input_kind {
                StepInputKind::Prompt => {
                    if step.prompt.contains('\n') {
                        let escaped = step.prompt.replace("\"\"\"", "\\\"\\\"\\\"");
                        out.push_str(&format!("prompt = \"\"\"\n{escaped}\"\"\"\n"));
                    } else {
                        out.push_str(&format!("prompt = {}\n", toml_quote(&step.prompt)));
                    }
                }
                StepInputKind::InputFile => {
                    out.push_str(&format!("input_file = {}\n", toml_quote(&step.input_file)));
                }
            }
            out.push_str(&format!(
                "on_escalate = {}\n",
                toml_quote(policy_str(step.on_escalate))
            ));
            out.push_str(&format!(
                "on_error = {}\n",
                toml_quote(policy_str(step.on_error))
            ));
        }
        out
    }

    pub fn to_pipeline_definition(&self) -> Result<PipelineDefinition> {
        let raw = self.to_toml();
        parse_pipeline_toml(&raw)
    }
}

#[derive(Debug, Clone)]
pub struct StageDraft {
    pub id: String,
    pub is_gate: bool,
    pub role: String,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub command: Option<String>,
    pub checks: Vec<String>,
    pub gate_mode: GateMode,
    pub expect_fail: bool,
    pub timeout_secs: Option<u64>,
    pub reads: Vec<String>,
    pub writes: Option<String>,
    pub edits: bool,
    pub verdict_gate: bool,
    pub next: Option<String>,
    pub on_pass: Option<String>,
    pub on_retry: Option<String>,
    pub on_fail: Option<String>,
}

impl StageDraft {
    pub fn from_unresolved(s: &UnresolvedStage) -> Self {
        let is_gate = s.is_command();
        let checks = if !s.checks.is_empty() {
            s.checks.clone()
        } else if let Some(cmd) = &s.command {
            vec![cmd.clone()]
        } else {
            Vec::new()
        };
        Self {
            id: s.id.clone(),
            is_gate,
            role: s.role.clone(),
            provider: s.provider,
            model: s.model.clone(),
            command: s.command.clone(),
            checks,
            gate_mode: s.gate_mode,
            expect_fail: s.expect_fail,
            timeout_secs: s.timeout_secs,
            reads: s.reads.clone(),
            writes: s.writes.clone(),
            edits: s.edits,
            verdict_gate: s.verdict_gate,
            next: s.next.clone(),
            on_pass: s.on_pass.clone(),
            on_retry: s.on_retry.clone(),
            on_fail: s.on_fail.clone(),
        }
    }

    pub fn new_llm(id: &str) -> Self {
        Self {
            id: id.to_string(),
            is_gate: false,
            role: "worker".to_string(),
            provider: None,
            model: None,
            command: None,
            checks: Vec::new(),
            gate_mode: GateMode::FailFast,
            expect_fail: false,
            timeout_secs: None,
            reads: vec!["input.md".to_string()],
            writes: None,
            edits: true,
            verdict_gate: false,
            next: Some("done".to_string()),
            on_pass: None,
            on_retry: None,
            on_fail: None,
        }
    }

    pub fn new_gate(id: &str, tpl: Option<&GateTemplate>) -> Self {
        match tpl {
            Some(t) => Self {
                id: id.to_string(),
                is_gate: true,
                role: String::new(),
                provider: None,
                model: None,
                command: None,
                checks: t.checks.clone(),
                gate_mode: t.gate_mode,
                expect_fail: t.expect_fail,
                timeout_secs: t.timeout_secs,
                reads: Vec::new(),
                writes: t.writes.clone(),
                edits: false,
                verdict_gate: false,
                next: None,
                on_pass: Some("done".to_string()),
                on_retry: None,
                on_fail: Some("implement".to_string()),
            },
            None => Self {
                id: id.to_string(),
                is_gate: true,
                role: String::new(),
                provider: None,
                model: None,
                command: None,
                checks: vec!["cargo test".to_string()],
                gate_mode: GateMode::FailFast,
                expect_fail: false,
                timeout_secs: None,
                reads: Vec::new(),
                writes: Some("gate.log".to_string()),
                edits: false,
                verdict_gate: false,
                next: None,
                on_pass: Some("done".to_string()),
                on_retry: None,
                on_fail: Some("implement".to_string()),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoopFileDraft {
    pub name: String,
    pub description: String,
    pub max_cycles: u32,
    pub stage_timeout_secs: u64,
    pub stall_secs: u64,
    pub tool_stall_secs: u64,
    pub max_duration_secs: u64,
    pub stages: Vec<StageDraft>,
    pub origin: ItemOrigin,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub raw_toml: String,
    pub validation: LoopValidationReport,
}

impl LoopFileDraft {
    pub fn from_unresolved(
        wf: &UnresolvedWorkflow,
        origin: ItemOrigin,
        path: Option<PathBuf>,
        raw_toml: String,
        validation: LoopValidationReport,
    ) -> Self {
        Self {
            name: wf.name.clone(),
            description: wf.description.clone(),
            max_cycles: wf.max_cycles,
            stage_timeout_secs: wf.stage_timeout_secs,
            stall_secs: wf.stall_secs,
            tool_stall_secs: wf.tool_stall_secs,
            max_duration_secs: wf.max_duration_secs,
            stages: wf.stages.iter().map(StageDraft::from_unresolved).collect(),
            origin,
            path,
            dirty: false,
            raw_toml,
            validation,
        }
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("name = {}\n", toml_quote(&self.name)));
        if !self.description.trim().is_empty() {
            out.push_str(&format!(
                "description = {}\n",
                toml_quote(&self.description)
            ));
        }
        out.push_str(&format!("max_cycles = {}\n", self.max_cycles));
        out.push_str(&format!(
            "stage_timeout_secs = {}\n",
            self.stage_timeout_secs
        ));
        out.push_str(&format!("stall_secs = {}\n", self.stall_secs));
        out.push_str(&format!("tool_stall_secs = {}\n", self.tool_stall_secs));
        out.push_str(&format!("max_duration_secs = {}\n", self.max_duration_secs));

        for st in &self.stages {
            out.push_str("\n[[stages]]\n");
            out.push_str(&format!("id = {}\n", toml_quote(&st.id)));
            if st.is_gate {
                if st.checks.len() == 1
                    && st.command.is_some()
                    && st.checks[0] == st.command.as_deref().unwrap_or("")
                {
                    out.push_str(&format!("command = {}\n", toml_quote(&st.checks[0])));
                } else {
                    let checks_toml = st
                        .checks
                        .iter()
                        .map(|c| toml_quote(c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!("checks = [{checks_toml}]\n"));
                }
                out.push_str(&format!(
                    "gate_mode = {}\n",
                    toml_quote(st.gate_mode.as_str())
                ));
                if st.expect_fail {
                    out.push_str("expect_fail = true\n");
                }
                if let Some(secs) = st.timeout_secs {
                    out.push_str(&format!("timeout_secs = {secs}\n"));
                }
                if let Some(w) = &st.writes {
                    if !w.trim().is_empty() {
                        out.push_str(&format!("writes = {}\n", toml_quote(w)));
                    }
                }
                if st.edits {
                    out.push_str("edits = true\n");
                }
                if let Some(p) = &st.on_pass {
                    if !p.trim().is_empty() {
                        out.push_str(&format!("on_pass = {}\n", toml_quote(p)));
                    }
                }
                if let Some(f) = &st.on_fail {
                    if !f.trim().is_empty() {
                        out.push_str(&format!("on_fail = {}\n", toml_quote(f)));
                    }
                }
            } else {
                out.push_str(&format!("role = {}\n", toml_quote(&st.role)));
                if let Some(prov) = st.provider {
                    out.push_str(&format!("provider = {}\n", toml_quote(prov.as_str())));
                }
                if let Some(m) = &st.model {
                    if !m.trim().is_empty() {
                        out.push_str(&format!("model = {}\n", toml_quote(m)));
                    }
                }
                let reads_toml = st
                    .reads
                    .iter()
                    .map(|r| toml_quote(r))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!("reads = [{reads_toml}]\n"));
                if let Some(w) = &st.writes {
                    if !w.trim().is_empty() {
                        out.push_str(&format!("writes = {}\n", toml_quote(w)));
                    }
                }
                out.push_str(&format!("edits = {}\n", st.edits));
                out.push_str(&format!("verdict_gate = {}\n", st.verdict_gate));
                if st.verdict_gate {
                    if let Some(p) = &st.on_pass {
                        if !p.trim().is_empty() {
                            out.push_str(&format!("on_pass = {}\n", toml_quote(p)));
                        }
                    }
                    if let Some(r) = &st.on_retry {
                        if !r.trim().is_empty() {
                            out.push_str(&format!("on_retry = {}\n", toml_quote(r)));
                        }
                    }
                } else if let Some(n) = &st.next {
                    if !n.trim().is_empty() {
                        out.push_str(&format!("next = {}\n", toml_quote(n)));
                    }
                }
            }
        }
        out
    }

    pub fn revalidate(&mut self, roles: &BTreeMap<String, String>) {
        self.raw_toml = self.to_toml();
        self.validation = validate_loop_for_tui(&self.raw_toml, roles, false);
    }
}

#[derive(Debug, Clone)]
pub struct RoleItem {
    pub name: String,
    pub content: String,
    pub origin: ItemOrigin,
    pub path: Option<PathBuf>,
    pub default_provider_model: Option<String>,
    pub has_verdict_marker: bool,
}

#[derive(Debug, Clone)]
pub struct GateTemplateItem {
    pub template: GateTemplate,
    pub origin: ItemOrigin,
    pub path: PathBuf,
    pub dirty: bool,
}

#[derive(Debug, Clone)]
pub enum BlocoEntry {
    Role(usize),
    GateTemplate(usize),
}

#[derive(Debug, Clone)]
pub enum EditTarget {
    NewWorkflowName,
    NewLoopName,
    WorkflowStepId(usize),
    WorkflowStepPrompt(usize),
    WorkflowStepInputFile(usize),
    LoopGlobalName,
    LoopGlobalDescription,
    LoopGlobalMaxCycles,
    LoopGlobalStageTimeout,
    LoopGlobalStallSecs,
    LoopGlobalToolStallSecs,
    LoopGlobalMaxDuration,
    StageId(usize),
    StageModel(usize),
    StageWrites(usize),
    StageTimeout(usize),
    StageAddCheck(usize),
    StageEditCheck(usize, usize),
    StageAddRead(usize),
    NewRoleName,
    NewRoleModel { name: String, provider: Provider },
    NewGateName,
    GateTemplateName(usize),
    GateTemplateDescription(usize),
    GateTemplateTimeout(usize),
    GateTemplateWrites(usize),
    GateTemplateAddCheck(usize),
    GateTemplateEditCheck(usize, usize),
    ResumeStepPrompt(String),
}

#[derive(Debug, Clone)]
pub struct OptionPicker {
    pub title: String,
    pub options: Vec<String>,
    pub selected: usize,
    pub kind: OptionPickerKind,
}

#[derive(Debug, Clone)]
pub enum OptionPickerKind {
    WorkflowStepLoop(usize),
    WorkflowStepOnEscalate(usize),
    WorkflowStepOnError(usize),
    LoopAddStageKind,
    LoopAddGateFromTemplate,
    StageRole(usize),
    StageProvider(usize),
    StageGateMode(usize),
    StageTransition {
        stage_idx: usize,
        field: TransitionField,
    },
    StageAddRead(usize),
    StageRemoveRead(usize),
    NewRoleProvider {
        name: String,
    },
    NewRoleVerdictGate {
        name: String,
        provider: Provider,
        model: Option<String>,
    },
    GateTemplateMode(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionField {
    Next,
    OnPass,
    OnRetry,
    OnFail,
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    DeleteWorkflowStep(usize),
    DeleteLoopStage(usize),
    DeleteRole(usize),
    DeleteGateTemplate(usize),
    RunWorkflow(String),
    SkipPausedStep(String),
    AbortPausedRun(String),
    CopyPresetLoopToRepo(usize),
}

#[derive(Debug, Clone)]
pub struct PendingEditorRequest {
    pub path: PathBuf,
    pub reload_target: EditorReloadTarget,
}

#[derive(Debug, Clone)]
pub enum EditorReloadTarget {
    Role {
        name: String,
    },
    WorkflowStepInputFile {
        wf_idx: usize,
        step_idx: usize,
    },
    WorkflowStepInlinePrompt {
        wf_idx: usize,
        step_idx: usize,
        temp_path: PathBuf,
    },
}

/// State of the `[Run Loop]` modal.
#[derive(Debug, Clone, Default)]
pub struct RunModal {
    pub loop_name: String,
    /// `true`: the input is an input-file path; `false`: an inline prompt.
    pub use_file: bool,
    pub input: TextInput,
}

#[derive(Debug, Clone)]
pub struct WorkflowTuiState {
    pub repo_root: PathBuf,
    pub global_loops_dir: Option<PathBuf>,
    pub sub_tab: WorkflowSubTab,
    pub focus: FocusPane,
    pub input_mode: InputMode,
    pub status_message: Option<String>,

    // Workflows
    pub workflows: Vec<WorkflowFileDraft>,
    pub active_workflow_idx: usize,
    pub selected_step_idx: usize,

    // Loops
    pub loops: Vec<LoopFileDraft>,
    pub active_loop_idx: usize,
    pub selected_stage_idx: usize,

    // Blocks
    pub roles: Vec<RoleItem>,
    pub gate_templates: Vec<GateTemplateItem>,
    pub selected_bloco_idx: usize,
    pub role_preview_scroll: u16,

    // Inspector & Validation
    pub inspector_field_idx: usize,
    pub validation_scroll: u16,
    pub toml_modal_content: String,
    pub toml_modal_scroll: u16,

    // Modals & Inputs
    pub text_input_label: String,
    pub text_input_buf: String,
    pub edit_target: Option<EditTarget>,
    pub option_picker: Option<OptionPicker>,
    pub confirm_prompt: Option<(String, ConfirmAction)>,
    pub editor_modal: Option<EditorModal>,
    pub modal_cursor: usize,

    // Pending external $EDITOR launch
    pub pending_editor: Option<PendingEditorRequest>,

    /// Liveness probe for `runner_pid` (injectable for tests).
    pub pid_alive: fn(u32) -> bool,
    pub toml_modal_title: String,

    // [Run Loop]
    pub run_modal: Option<RunModal>,
    pub spawner: Arc<dyn Spawner>,
}

impl Default for WorkflowTuiState {
    fn default() -> Self {
        let repo_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new(repo_root, default_global_loops_dir())
    }
}

fn default_global_loops_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".config").join("tchelvis").join("loops"))
}

impl WorkflowTuiState {
    pub fn new(repo_root: PathBuf, global_loops_dir: Option<PathBuf>) -> Self {
        let mut state = Self {
            repo_root,
            global_loops_dir,
            sub_tab: WorkflowSubTab::Loops,
            focus: FocusPane::LeftList,
            input_mode: InputMode::Normal,
            status_message: None,
            workflows: Vec::new(),
            active_workflow_idx: 0,
            selected_step_idx: 0,
            loops: Vec::new(),
            active_loop_idx: 0,
            selected_stage_idx: 0,
            roles: Vec::new(),
            gate_templates: Vec::new(),
            selected_bloco_idx: 0,
            role_preview_scroll: 0,
            inspector_field_idx: 0,
            validation_scroll: 0,
            toml_modal_content: String::new(),
            toml_modal_scroll: 0,
            text_input_label: String::new(),
            text_input_buf: String::new(),
            edit_target: None,
            option_picker: None,
            confirm_prompt: None,
            editor_modal: None,
            modal_cursor: 0,
            pending_editor: None,
            pid_alive: process_alive,
            toml_modal_title: " TOML Preview (read-only) [Esc/v] ".to_string(),
            run_modal: None,
            spawner: Arc::new(ProcessSpawner::default()),
        };
        state.reload_all();
        state
    }

    pub fn reload_all(&mut self) {
        self.load_roles();
        self.load_gate_templates();
        self.load_loops();
        self.load_workflows();
    }

    pub fn roles_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for r in &self.roles {
            map.insert(r.name.clone(), r.content.clone());
        }
        map
    }

    pub fn load_roles(&mut self) {
        const MAX_ROLE_BYTES: usize = 256 * 1024;
        let model_defaults = load_project_models_with_fallback(&self.repo_root)
            .ok()
            .flatten()
            .map(|pm| pm.defaults)
            .unwrap_or_default();

        let mut by_name: BTreeMap<String, RoleItem> = BTreeMap::new();

        for (name, content) in DEFAULT_ROLES {
            by_name.insert(
                (*name).to_string(),
                RoleItem {
                    name: (*name).to_string(),
                    content: (*content).to_string(),
                    origin: ItemOrigin::BuiltIn,
                    path: None,
                    default_provider_model: model_defaults.get(*name).map(format_role_default),
                    has_verdict_marker: content.contains("VERDICT:"),
                },
            );
        }

        if let Some(gdir) = &self.global_loops_dir {
            let roles_dir = gdir.join("roles");
            for (name, path, content) in read_dir_ext(&roles_dir, "md") {
                by_name.insert(
                    name.clone(),
                    RoleItem {
                        name: name.clone(),
                        has_verdict_marker: content.contains("VERDICT:"),
                        content,
                        origin: ItemOrigin::Global,
                        path: Some(path),
                        default_provider_model: model_defaults.get(&name).map(format_role_default),
                    },
                );
            }
        }

        let roots = LoopsRoots::for_repo(&self.repo_root);
        for root in roots.catalog_roots() {
            for (name, path, content) in read_loops_dir_ext(root, "roles", "md", MAX_ROLE_BYTES) {
                by_name.insert(
                    name.clone(),
                    RoleItem {
                        name: name.clone(),
                        has_verdict_marker: content.contains("VERDICT:"),
                        content,
                        origin: ItemOrigin::Repo,
                        path: Some(path),
                        default_provider_model: model_defaults.get(&name).map(format_role_default),
                    },
                );
            }
        }

        self.roles = by_name.into_values().collect();
        self.clamp_bloco_selection();
    }

    pub fn load_gate_templates(&mut self) {
        const MAX_GATE_BYTES: usize = 256 * 1024;
        let mut by_name: BTreeMap<String, GateTemplateItem> = BTreeMap::new();

        if let Some(gdir) = &self.global_loops_dir {
            let gates_dir = gdir.join("gates");
            for (name, path, content) in read_dir_ext(&gates_dir, "toml") {
                if let Ok(tpl) = parse_gate_template(&content) {
                    by_name.insert(
                        name,
                        GateTemplateItem {
                            template: tpl,
                            origin: ItemOrigin::Global,
                            path,
                            dirty: false,
                        },
                    );
                }
            }
        }

        let roots = LoopsRoots::for_repo(&self.repo_root);
        for root in roots.catalog_roots() {
            for (name, path, content) in read_loops_dir_ext(root, "gates", "toml", MAX_GATE_BYTES) {
                if let Ok(tpl) = parse_gate_template(&content) {
                    by_name.insert(
                        name,
                        GateTemplateItem {
                            template: tpl,
                            origin: ItemOrigin::Repo,
                            path,
                            dirty: false,
                        },
                    );
                }
            }
        }

        self.gate_templates = by_name.into_values().collect();
        self.clamp_bloco_selection();
    }

    pub fn load_loops(&mut self) {
        const MAX_LOOP_BYTES: usize = 256 * 1024;
        let roles_map = self.roles_map();
        let mut items: Vec<LoopFileDraft> = Vec::new();
        let mut seen = BTreeMap::<String, usize>::new();

        let roots = LoopsRoots::for_repo(&self.repo_root);
        for root in roots.lookup_roots() {
            for (_, path, raw) in read_loops_dir_ext(root, "loops", "toml", MAX_LOOP_BYTES) {
                if let Some(draft) =
                    build_loop_draft(&raw, ItemOrigin::Repo, Some(path), &roles_map)
                {
                    if !seen.contains_key(&draft.name) {
                        seen.insert(draft.name.clone(), items.len());
                        items.push(draft);
                    }
                }
            }
        }

        if let Some(gdir) = &self.global_loops_dir {
            let global_wf_dir = gdir.join("workflows");
            for (_, path, raw) in read_dir_ext(&global_wf_dir, "toml") {
                if let Some(draft) =
                    build_loop_draft(&raw, ItemOrigin::Global, Some(path), &roles_map)
                {
                    if !seen.contains_key(&draft.name) {
                        seen.insert(draft.name.clone(), items.len());
                        items.push(draft);
                    }
                }
            }
        }

        for (_, raw) in PRESET_WORKFLOWS {
            if let Some(draft) = build_loop_draft(raw, ItemOrigin::Preset, None, &roles_map) {
                if !seen.contains_key(&draft.name) {
                    seen.insert(draft.name.clone(), items.len());
                    items.push(draft);
                }
            }
        }

        self.loops = items;
        if self.active_loop_idx >= self.loops.len() {
            self.active_loop_idx = 0;
        }
        self.selected_stage_idx = 0;
    }

    pub fn load_workflows(&mut self) {
        const MAX_WORKFLOW_BYTES: usize = 256 * 1024;
        let runs_dir = self.repo_root.join(".loops").join("workflow-runs");
        let latest_runs = load_latest_runs_by_workflow(&runs_dir);

        let mut by_name: BTreeMap<String, WorkflowFileDraft> = BTreeMap::new();
        let roots = LoopsRoots::for_repo(&self.repo_root);
        for root in roots.catalog_roots() {
            for (_, path, raw) in read_loops_dir_ext(root, "workflows", "toml", MAX_WORKFLOW_BYTES)
            {
                if let Ok(def) = parse_pipeline_toml(&raw) {
                    let run_state = latest_runs.get(&def.name).cloned();
                    let steps = def
                        .steps
                        .into_iter()
                        .map(|s| {
                            let (input_kind, prompt, input_file) = match s.input {
                                StepInput::Prompt(p) => (StepInputKind::Prompt, p, String::new()),
                                StepInput::InputFile(f) => (
                                    StepInputKind::InputFile,
                                    String::new(),
                                    f.to_string_lossy().to_string(),
                                ),
                            };
                            WorkflowStepDraft {
                                id: s.id,
                                loop_name: s.loop_name,
                                input_kind,
                                prompt,
                                input_file,
                                on_escalate: s.on_escalate,
                                on_error: s.on_error,
                            }
                        })
                        .collect();
                    let key = def.name.clone();
                    by_name.insert(
                        key,
                        WorkflowFileDraft {
                            name: def.name,
                            description: def.description.unwrap_or_default(),
                            path,
                            steps,
                            dirty: false,
                            run_state,
                            legacy: false,
                        },
                    );
                } else if is_legacy_loop_toml(&raw) {
                    let name = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let key = name.clone();
                    by_name.insert(
                        key,
                        WorkflowFileDraft {
                            name,
                            description: String::new(),
                            path,
                            steps: Vec::new(),
                            dirty: false,
                            run_state: None,
                            legacy: true,
                        },
                    );
                }
            }
        }
        let items: Vec<WorkflowFileDraft> = by_name.into_values().collect();
        if old_layout_detected(&self.repo_root) {
            self.status_message = Some(OLD_LAYOUT_MESSAGE.to_string());
        }
        self.workflows = items;
        if self.active_workflow_idx >= self.workflows.len() {
            self.active_workflow_idx = 0;
        }
        self.selected_step_idx = 0;
    }

    /// Re-reads the latest run state of every workflow from `state.json`.
    pub fn refresh_runs(&mut self) {
        let runs_dir = self.repo_root.join(".loops").join("workflow-runs");
        let latest = load_latest_runs_by_workflow(&runs_dir);
        for wf in &mut self.workflows {
            wf.run_state = latest.get(&wf.name).cloned();
        }
    }

    /// Run-control actions allowed for the active workflow's last run.
    pub fn available_run_actions(&self) -> Vec<RunAction> {
        self.active_workflow()
            .and_then(|w| w.run_state.as_ref())
            .map(|st| run_actions(st, self.pid_alive))
            .unwrap_or_default()
    }

    pub fn active_workflow(&self) -> Option<&WorkflowFileDraft> {
        self.workflows.get(self.active_workflow_idx)
    }

    pub fn active_workflow_mut(&mut self) -> Option<&mut WorkflowFileDraft> {
        self.workflows.get_mut(self.active_workflow_idx)
    }

    pub fn active_loop(&self) -> Option<&LoopFileDraft> {
        self.loops.get(self.active_loop_idx)
    }

    pub fn active_loop_mut(&mut self) -> Option<&mut LoopFileDraft> {
        self.loops.get_mut(self.active_loop_idx)
    }

    pub fn bloco_entries(&self) -> Vec<BlocoEntry> {
        let mut out = Vec::with_capacity(self.roles.len() + self.gate_templates.len());
        for i in 0..self.roles.len() {
            out.push(BlocoEntry::Role(i));
        }
        for i in 0..self.gate_templates.len() {
            out.push(BlocoEntry::GateTemplate(i));
        }
        out
    }

    fn clamp_bloco_selection(&mut self) {
        let total = self.roles.len() + self.gate_templates.len();
        if total == 0 {
            self.selected_bloco_idx = 0;
        } else if self.selected_bloco_idx >= total {
            self.selected_bloco_idx = total - 1;
        }
    }

    pub fn workflow_validation_report(&self) -> LoopValidationReport {
        let mut report = LoopValidationReport::default();
        let Some(wf) = self.active_workflow() else {
            return report;
        };
        if wf.steps.is_empty() {
            report.errors.push(ValidationIssue {
                code: "empty_workflow".to_string(),
                stage_id: None,
                field: Some("steps".to_string()),
                message: "Workflow has no Steps.".to_string(),
            });
            return report;
        }
        for step in &wf.steps {
            match self.loops.iter().find(|l| l.name == step.loop_name) {
                None => {
                    report.errors.push(ValidationIssue {
                        code: "missing_loop".to_string(),
                        stage_id: Some(step.id.clone()),
                        field: Some("loop".to_string()),
                        message: format!("Step '{}': Loop '{}' not found", step.id, step.loop_name),
                    });
                }
                Some(lp) => {
                    for err in &lp.validation.errors {
                        report.errors.push(ValidationIssue {
                            code: err.code.clone(),
                            stage_id: Some(format!("{}/{}", step.id, lp.name)),
                            field: err.field.clone(),
                            message: err.message.clone(),
                        });
                    }
                    for warn in &lp.validation.warnings {
                        report.warnings.push(ValidationIssue {
                            code: warn.code.clone(),
                            stage_id: Some(format!("{}/{}", step.id, lp.name)),
                            field: warn.field.clone(),
                            message: warn.message.clone(),
                        });
                    }
                }
            }
        }
        report
    }

    pub fn active_validation_report(&self) -> LoopValidationReport {
        match self.sub_tab {
            WorkflowSubTab::Workflows => self.workflow_validation_report(),
            WorkflowSubTab::Loops => self
                .active_loop()
                .map(|l| l.validation.clone())
                .unwrap_or_default(),
            WorkflowSubTab::Blocks => {
                let mut report = LoopValidationReport::default();
                let entries = self.bloco_entries();
                if let Some(entry) = entries.get(self.selected_bloco_idx) {
                    match entry {
                        BlocoEntry::Role(idx) => {
                            if let Some(role) = self.roles.get(*idx) {
                                if !role.has_verdict_marker {
                                    report.warnings.push(ValidationIssue {
                                        code: "no_verdict_marker".to_string(),
                                        stage_id: Some(role.name.clone()),
                                        field: None,
                                        message: "Role does not contain 'VERDICT:' marker (ok for worker/planner, warning if used with verdict_gate=true)".to_string(),
                                    });
                                }
                            }
                        }
                        BlocoEntry::GateTemplate(idx) => {
                            if let Some(tpl) = self.gate_templates.get(*idx) {
                                if let Ok(raw) = serialize_gate_template(&tpl.template) {
                                    if let Err(errs) = parse_gate_template(&raw) {
                                        for e in errs {
                                            report.errors.push(ValidationIssue {
                                                code: "gate_template_invalid".to_string(),
                                                stage_id: Some(tpl.template.name.clone()),
                                                field: None,
                                                message: e,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                report
            }
        }
    }

    /// Handles a key event inside the `Loops` tab.
    /// Returns `Ok(true)` only when the user requests quitting the entire TUI.
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        // Modal / non-normal input modes suppress all global shortcuts (`q`, `1..3`, etc.)
        match self.input_mode {
            InputMode::EditingText => {
                self.handle_editing_text_key(key);
                self.return_to_editor_modal();
                return Ok(false);
            }
            InputMode::SelectingOption => {
                self.handle_selecting_option_key(key);
                self.return_to_editor_modal();
                return Ok(false);
            }
            InputMode::ConfirmModal => {
                self.handle_confirm_modal_key(key);
                self.return_to_editor_modal();
                return Ok(false);
            }
            InputMode::TomlModal => {
                self.handle_toml_modal_key(key);
                self.return_to_editor_modal();
                return Ok(false);
            }
            InputMode::EditorModal => {
                self.handle_editor_modal_key(key);
                return Ok(false);
            }
            InputMode::RunModal => {
                self.handle_run_modal_key(key);
                return Ok(false);
            }
            InputMode::Normal => {}
        }

        if self.sub_tab == WorkflowSubTab::Workflows {
            self.refresh_runs();
            let action = match key.code {
                KeyCode::Char('x') => Some(RunAction::Stop),
                KeyCode::Char('r') => Some(RunAction::Resume),
                KeyCode::Char('S') => Some(RunAction::Skip),
                KeyCode::Char('A') => Some(RunAction::Abort),
                KeyCode::Char('o') => Some(RunAction::Logs),
                _ => None,
            };
            if let Some(action) = action {
                self.run_control(action);
                return Ok(false);
            }
            if key.code == KeyCode::Delete {
                self.request_delete_item();
                return Ok(false);
            }
        }

        if self.sub_tab == WorkflowSubTab::Loops {
            let action = match key.code {
                KeyCode::Char('-') => Some(LoopAction::MaxCyclesDec),
                KeyCode::Char('+') | KeyCode::Char('=') => Some(LoopAction::MaxCyclesInc),
                KeyCode::Char('L') => Some(LoopAction::AddLlmStage),
                KeyCode::Char('G') => Some(LoopAction::AddGateStage),
                _ => None,
            };
            if let Some(action) = action {
                self.handle_action(action);
                return Ok(false);
            }
        }

        // Normal mode shortcuts
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            KeyCode::Char('1') => {
                self.sub_tab = WorkflowSubTab::Workflows;
                self.focus = FocusPane::LeftList;
                self.inspector_field_idx = 0;
                return Ok(false);
            }
            KeyCode::Char('2') => {
                self.sub_tab = WorkflowSubTab::Loops;
                self.focus = FocusPane::LeftList;
                self.inspector_field_idx = 0;
                return Ok(false);
            }
            KeyCode::Char('3') => {
                self.sub_tab = WorkflowSubTab::Blocks;
                self.focus = FocusPane::LeftList;
                self.inspector_field_idx = 0;
                return Ok(false);
            }
            KeyCode::Char('v') => {
                self.open_toml_modal();
                return Ok(false);
            }
            KeyCode::Char('s') => {
                self.save_active_item();
                return Ok(false);
            }
            KeyCode::Char('n') => {
                self.start_create_new();
                return Ok(false);
            }
            KeyCode::Char('a') => {
                self.start_add_item();
                return Ok(false);
            }
            KeyCode::Char('d') => {
                self.request_delete_item();
                return Ok(false);
            }
            KeyCode::Char('e') => {
                self.request_open_in_editor();
                return Ok(false);
            }
            KeyCode::Char('R') => {
                self.trigger_run();
                return Ok(false);
            }
            _ => {}
        }

        // Focus-specific navigation
        match self.focus {
            FocusPane::LeftList => self.handle_left_list_key(key),
            FocusPane::Inspector => self.handle_inspector_key(key),
            FocusPane::ValidationLog => self.handle_validation_key(key),
        }

        Ok(false)
    }

    fn handle_left_list_key(&mut self, key: KeyEvent) {
        if self.sub_tab == WorkflowSubTab::Loops {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.move_left_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_left_selection(1),
                KeyCode::Tab | KeyCode::Char('l') | KeyCode::Enter => self.focus_stage_cards(),
                _ => {}
            }
            return;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.sub_tab == WorkflowSubTab::Workflows {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.move_left_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_left_selection(1),
                KeyCode::Tab | KeyCode::Char('l') | KeyCode::Enter => {
                    self.focus = FocusPane::Inspector;
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Up if shift => self.reorder_selected(-1),
            KeyCode::Down if shift => self.reorder_selected(1),
            KeyCode::Char('K') => self.reorder_selected(-1),
            KeyCode::Char('J') => self.reorder_selected(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_left_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_left_selection(1),
            KeyCode::Tab | KeyCode::Char('l') | KeyCode::Enter => {
                self.focus = FocusPane::Inspector;
                self.inspector_field_idx = 0;
            }
            _ => {}
        }
    }

    /// Moves focus from the loops list to the stage cards; the field cursor lands on the
    /// selected stage's first field (stage editing by drill-in arrives with ticket 12).
    fn focus_stage_cards(&mut self) {
        self.focus = FocusPane::Inspector;
        self.inspector_field_idx = LOOP_GLOBAL_FIELDS;
    }

    /// `true` when the cards pane has the loop header (not a stage card) selected.
    fn header_selected(&self) -> bool {
        self.inspector_field_idx < LOOP_GLOBAL_FIELDS
    }

    fn handle_stage_cards_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let len = self.active_loop().map(|l| l.stages.len()).unwrap_or(0);
        let on_header = self.header_selected();
        match key.code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::Char('h') => self.focus = FocusPane::LeftList,
            KeyCode::Up if shift && !on_header => self.reorder_selected(-1),
            KeyCode::Down if shift && !on_header => self.reorder_selected(1),
            KeyCode::Char('K') if !on_header => self.reorder_selected(-1),
            KeyCode::Char('J') if !on_header => self.reorder_selected(1),
            KeyCode::Up | KeyCode::Char('k') => {
                if on_header {
                    if len > 0 {
                        self.selected_stage_idx = len - 1;
                        self.inspector_field_idx = LOOP_GLOBAL_FIELDS;
                    }
                } else if self.selected_stage_idx == 0 {
                    self.inspector_field_idx = 0;
                } else {
                    self.selected_stage_idx -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if on_header {
                    if len > 0 {
                        self.selected_stage_idx = 0;
                        self.inspector_field_idx = LOOP_GLOBAL_FIELDS;
                    }
                } else if self.selected_stage_idx + 1 >= len {
                    self.inspector_field_idx = 0;
                } else {
                    self.selected_stage_idx += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if on_header {
                    self.open_editor_modal(EditorModal::LoopSettings);
                } else if len > 0 {
                    self.open_editor_modal(EditorModal::Stage);
                }
            }
            _ => {}
        }
    }

    fn open_editor_modal(&mut self, modal: EditorModal) {
        let available = if modal == EditorModal::Step {
            self.active_workflow()
                .is_some_and(|w| self.selected_step_idx < w.steps.len())
        } else {
            self.active_loop().is_some()
        };
        if !available {
            return;
        }
        self.editor_modal = Some(modal);
        self.modal_cursor = 0;
        self.input_mode = InputMode::EditorModal;
    }

    /// After a nested modal (text input, picker, confirm, TOML) closes, reveal the editor again.
    fn return_to_editor_modal(&mut self) {
        if self.input_mode == InputMode::Normal && self.editor_modal.is_some() {
            self.input_mode = InputMode::EditorModal;
        }
    }

    fn editor_modal_len(&self) -> usize {
        match self.editor_modal {
            Some(EditorModal::LoopSettings) => LOOP_SETTINGS_FIELDS.len(),
            Some(EditorModal::Step) => 6,
            Some(EditorModal::Stage) => self
                .active_loop()
                .and_then(|l| l.stages.get(self.selected_stage_idx))
                .map(|s| stage_field_rows(s).len())
                .unwrap_or(0),
            None => 0,
        }
    }

    fn handle_step_modal_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let len = self.editor_modal_len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.editor_modal = None;
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Up | KeyCode::Char('k') if !shift => {
                self.modal_cursor = self.modal_cursor.checked_sub(1).unwrap_or(len - 1);
            }
            KeyCode::Down | KeyCode::Char('j') if !shift => {
                self.modal_cursor = (self.modal_cursor + 1) % len;
            }
            KeyCode::Char('v') => self.open_toml_modal(),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_step_field(self.modal_cursor),
            _ => {}
        }
    }

    fn activate_step_field(&mut self, field: usize) {
        let step_idx = self.selected_step_idx;
        let Some(step) = self
            .active_workflow()
            .and_then(|w| w.steps.get(step_idx))
            .cloned()
        else {
            return;
        };
        match field {
            0 => self.begin_text_edit(
                "Step id (slug [a-z0-9-]+):".to_string(),
                step.id,
                EditTarget::WorkflowStepId(step_idx),
            ),
            1 => {
                let options: Vec<String> = self
                    .loops
                    .iter()
                    .map(|l| {
                        let badge = if l.validation.is_ok() { "✓" } else { "✗" };
                        format!("{} [{badge}]", l.name)
                    })
                    .collect();
                if !options.is_empty() {
                    let selected = self
                        .loops
                        .iter()
                        .position(|l| l.name == step.loop_name)
                        .unwrap_or(0);
                    self.option_picker = Some(OptionPicker {
                        title: "Select Loop".to_string(),
                        options,
                        selected,
                        kind: OptionPickerKind::WorkflowStepLoop(step_idx),
                    });
                    self.input_mode = InputMode::SelectingOption;
                }
            }
            2 => {
                if let Some(wf) = self.active_workflow_mut() {
                    if let Some(st) = wf.steps.get_mut(step_idx) {
                        st.input_kind = match st.input_kind {
                            StepInputKind::Prompt => StepInputKind::InputFile,
                            StepInputKind::InputFile => StepInputKind::Prompt,
                        };
                        wf.dirty = true;
                    }
                }
            }
            3 => match step.input_kind {
                StepInputKind::Prompt => self.begin_text_edit(
                    "Step inline prompt:".to_string(),
                    step.prompt,
                    EditTarget::WorkflowStepPrompt(step_idx),
                ),
                StepInputKind::InputFile => self.begin_text_edit(
                    "Relative path (input_file):".to_string(),
                    step.input_file,
                    EditTarget::WorkflowStepInputFile(step_idx),
                ),
            },
            4 | 5 => {
                let (title, kind, current) = if field == 4 {
                    (
                        "on_escalate",
                        OptionPickerKind::WorkflowStepOnEscalate(step_idx),
                        step.on_escalate,
                    )
                } else {
                    (
                        "on_error",
                        OptionPickerKind::WorkflowStepOnError(step_idx),
                        step.on_error,
                    )
                };
                self.option_picker = Some(OptionPicker {
                    title: title.to_string(),
                    options: POLICY_OPTIONS.iter().map(|s| s.to_string()).collect(),
                    selected: policy_index(current),
                    kind,
                });
                self.input_mode = InputMode::SelectingOption;
            }
            _ => {}
        }
    }

    fn handle_editor_modal_key(&mut self, key: KeyEvent) {
        if self.editor_modal == Some(EditorModal::Step) {
            self.handle_step_modal_key(key);
            return;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let len = self.editor_modal_len();
        let stage = self.editor_modal == Some(EditorModal::Stage);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.editor_modal = None;
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Up | KeyCode::Char('k') if !shift && len > 0 => {
                self.modal_cursor = self.modal_cursor.checked_sub(1).unwrap_or(len - 1);
            }
            KeyCode::Down | KeyCode::Char('j') if !shift && len > 0 => {
                self.modal_cursor = (self.modal_cursor + 1) % len;
            }
            KeyCode::Up if stage => self.reorder_selected(-1),
            KeyCode::Down if stage => self.reorder_selected(1),
            KeyCode::Char('K') if stage => self.reorder_selected(-1),
            KeyCode::Char('J') if stage => self.reorder_selected(1),
            KeyCode::Char('v') => self.open_toml_modal(),
            KeyCode::Enter | KeyCode::Char(' ') if self.modal_cursor < len => {
                self.inspector_field_idx = match self.editor_modal {
                    Some(EditorModal::LoopSettings) => LOOP_SETTINGS_FIELDS[self.modal_cursor],
                    _ => LOOP_GLOBAL_FIELDS + self.modal_cursor,
                };
                self.activate_loop_field();
                // Fields that open a nested modal switch `input_mode`; toggles stay here.
                self.inspector_field_idx = if stage { LOOP_GLOBAL_FIELDS } else { 0 };
                self.modal_cursor = self
                    .modal_cursor
                    .min(self.editor_modal_len().saturating_sub(1));
            }
            _ => {}
        }
    }

    /// Single dispatch for the Loops actions; keys and clicks both land here.
    pub fn handle_action(&mut self, action: LoopAction) {
        if self.sub_tab != WorkflowSubTab::Loops || self.input_mode != InputMode::Normal {
            return;
        }
        match action {
            LoopAction::MaxCyclesDec | LoopAction::MaxCyclesInc => {
                let roles = self.roles_map();
                let Some(lp) = self.active_loop_mut() else {
                    return;
                };
                let next = if action == LoopAction::MaxCyclesDec {
                    lp.max_cycles.saturating_sub(1)
                } else {
                    lp.max_cycles.saturating_add(1)
                }
                .clamp(*MAX_CYCLES_RANGE.start(), *MAX_CYCLES_RANGE.end());
                if next != lp.max_cycles {
                    lp.max_cycles = next;
                    lp.dirty = true;
                    lp.revalidate(&roles);
                }
            }
            LoopAction::AddLlmStage | LoopAction::AddGateStage => {
                self.start_add_item();
                if let Some(picker) = self.option_picker.as_mut() {
                    picker.selected = usize::from(action == LoopAction::AddGateStage);
                }
            }
            LoopAction::RemoveStage => self.request_delete_item(),
            LoopAction::Toml => self.open_toml_modal(),
            LoopAction::SelectStage(idx) => {
                if self.active_loop().is_some_and(|l| idx < l.stages.len()) {
                    self.selected_stage_idx = idx;
                    self.focus = FocusPane::Inspector;
                    self.inspector_field_idx = LOOP_GLOBAL_FIELDS;
                }
            }
            LoopAction::OpenSettings => {
                self.focus = FocusPane::Inspector;
                self.inspector_field_idx = 0;
                self.open_editor_modal(EditorModal::LoopSettings);
            }
        }
    }

    fn handle_inspector_key(&mut self, key: KeyEvent) {
        if self.sub_tab == WorkflowSubTab::Loops {
            self.handle_stage_cards_key(key);
            return;
        }
        if self.sub_tab == WorkflowSubTab::Workflows {
            self.handle_step_cards_key(key);
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('h') => {
                self.focus = FocusPane::LeftList;
            }
            KeyCode::Tab => {
                self.focus = FocusPane::ValidationLog;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.inspector_field_idx > 0 {
                    self.inspector_field_idx -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let max = self.inspector_field_count().saturating_sub(1);
                if self.inspector_field_idx < max {
                    self.inspector_field_idx += 1;
                }
            }
            KeyCode::PageDown => {
                self.role_preview_scroll = self.role_preview_scroll.saturating_add(5);
            }
            KeyCode::PageUp => {
                self.role_preview_scroll = self.role_preview_scroll.saturating_sub(5);
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.role_preview_scroll = self.role_preview_scroll.saturating_add(5);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.role_preview_scroll = self.role_preview_scroll.saturating_sub(5);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.activate_inspector_field();
            }
            KeyCode::Char('K') => self.reorder_selected_check(-1),
            KeyCode::Char('J') => self.reorder_selected_check(1),
            _ => {}
        }
    }

    fn handle_step_cards_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let len = self.active_workflow().map(|w| w.steps.len()).unwrap_or(0);
        match key.code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::Char('h') => self.focus = FocusPane::LeftList,
            KeyCode::Up if shift => self.reorder_selected(-1),
            KeyCode::Down if shift => self.reorder_selected(1),
            KeyCode::Char('K') => self.reorder_selected(-1),
            KeyCode::Char('J') => self.reorder_selected(1),
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_step_idx = self.selected_step_idx.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_step_idx + 1 < len {
                    self.selected_step_idx += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') if len > 0 => {
                self.open_editor_modal(EditorModal::Step);
            }
            _ => {}
        }
    }

    /// Run control (`[x]`/`[r]`/`[S]`/`[A]`/`[o]`): gated by the last run's state; every
    /// effect goes through the CLI via the spawner.
    fn run_control(&mut self, action: RunAction) {
        if !self.available_run_actions().contains(&action) {
            return;
        }
        let Some(run_id) = self
            .active_workflow()
            .and_then(|w| w.run_state.as_ref())
            .map(|s| s.pipeline_run_id.clone())
        else {
            return;
        };
        match action {
            RunAction::Stop => {
                let args = launch::workflow_control_args("stop", &run_id);
                self.spawn_cli(&args, format!("Stopping run {run_id}"));
            }
            RunAction::Resume => self.begin_text_edit(
                "Resume prompt (empty keeps the step prompt):".to_string(),
                String::new(),
                EditTarget::ResumeStepPrompt(run_id),
            ),
            RunAction::Skip => {
                self.confirm_prompt = Some((
                    format!("Skip the current step of run {run_id}? [y/N]"),
                    ConfirmAction::SkipPausedStep(run_id),
                ));
                self.input_mode = InputMode::ConfirmModal;
            }
            RunAction::Abort => {
                self.confirm_prompt = Some((
                    format!("Abort run {run_id}? [y/N]"),
                    ConfirmAction::AbortPausedRun(run_id),
                ));
                self.input_mode = InputMode::ConfirmModal;
            }
            RunAction::Logs => {
                let path = self
                    .repo_root
                    .join(".loops")
                    .join("workflow-runs")
                    .join(&run_id)
                    .join("runner.log");
                self.toml_modal_content = fs::read_to_string(&path)
                    .unwrap_or_else(|_| format!("# No runner.log for run {run_id}"));
                self.toml_modal_title = format!(" runner.log — {run_id} [Esc/q] ");
                self.toml_modal_scroll = 0;
                self.input_mode = InputMode::TomlModal;
            }
        }
    }

    fn spawn_cli(&mut self, args: &[String], ok_msg: String) {
        self.status_message = Some(match self.spawner.spawn(&self.repo_root, args) {
            Ok(()) => ok_msg,
            Err(e) => format!("Failed to launch: {e}"),
        });
    }

    fn handle_validation_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Tab => {
                self.focus = FocusPane::LeftList;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.validation_scroll = self.validation_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.validation_scroll = self.validation_scroll.saturating_add(1);
            }
            _ => {}
        }
    }

    fn handle_editing_text_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.input_mode = InputMode::Normal;
                self.edit_target = None;
                self.text_input_buf.clear();
                self.status_message = Some("Edit cancelled.".to_string());
            }
            KeyCode::Enter => {
                let val = self.text_input_buf.clone();
                if let Some(target) = self.edit_target.take() {
                    self.apply_edit_target(target, val);
                }
                self.input_mode = InputMode::Normal;
                self.text_input_buf.clear();
            }
            KeyCode::Backspace => {
                self.text_input_buf.pop();
            }
            KeyCode::Char(c) => {
                self.text_input_buf.push(c);
            }
            _ => {}
        }
    }

    fn handle_selecting_option_key(&mut self, key: KeyEvent) {
        let Some(picker) = self.option_picker.as_mut() else {
            self.input_mode = InputMode::Normal;
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.option_picker = None;
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !picker.options.is_empty() {
                    picker.selected = if picker.selected == 0 {
                        picker.options.len() - 1
                    } else {
                        picker.selected - 1
                    };
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !picker.options.is_empty() {
                    picker.selected = (picker.selected + 1) % picker.options.len();
                }
            }
            KeyCode::Enter => {
                if let Some(picker) = self.option_picker.take() {
                    self.input_mode = InputMode::Normal;
                    if let Some(choice) = picker.options.get(picker.selected).cloned() {
                        self.apply_option_picker(picker.kind, picker.selected, choice);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_confirm_modal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some((_, action)) = self.confirm_prompt.take() {
                    self.input_mode = InputMode::Normal;
                    self.execute_confirm_action(action);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.confirm_prompt = None;
                self.input_mode = InputMode::Normal;
                self.status_message = Some("Action cancelled.".to_string());
            }
            _ => {}
        }
    }

    fn handle_toml_modal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('v') | KeyCode::Char('q') => {
                self.input_mode = InputMode::Normal;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.toml_modal_scroll = self.toml_modal_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.toml_modal_scroll = self.toml_modal_scroll.saturating_add(1);
            }
            _ => {}
        }
    }

    fn move_left_selection(&mut self, delta: isize) {
        let len = match self.sub_tab {
            WorkflowSubTab::Workflows => self.workflows.len(),
            WorkflowSubTab::Loops => self.loops.len(),
            WorkflowSubTab::Blocks => self.roles.len() + self.gate_templates.len(),
        };
        if len == 0 {
            return;
        }
        let cur = match self.sub_tab {
            WorkflowSubTab::Workflows => self.active_workflow_idx,
            WorkflowSubTab::Loops => self.active_loop_idx,
            WorkflowSubTab::Blocks => self.selected_bloco_idx,
        };
        let next = if delta < 0 {
            if cur == 0 {
                len - 1
            } else {
                cur - 1
            }
        } else {
            (cur + 1) % len
        };
        match self.sub_tab {
            WorkflowSubTab::Workflows => {
                self.active_workflow_idx = next;
                self.selected_step_idx = 0;
            }
            WorkflowSubTab::Loops => {
                self.active_loop_idx = next;
                self.selected_stage_idx = 0;
            }
            WorkflowSubTab::Blocks => {
                self.selected_bloco_idx = next;
                self.role_preview_scroll = 0;
            }
        }
        self.inspector_field_idx = 0;
    }

    fn reorder_selected(&mut self, delta: isize) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {
                let idx = self.selected_step_idx;
                let Some(wf) = self.active_workflow_mut() else {
                    return;
                };
                if wf.steps.len() < 2 {
                    return;
                }
                let target = (idx as isize + delta).clamp(0, wf.steps.len() as isize - 1) as usize;
                if target != idx {
                    wf.steps.swap(idx, target);
                    wf.dirty = true;
                    self.selected_step_idx = target;
                    self.status_message = Some(format!("Step moved to position {}.", target + 1));
                }
            }
            WorkflowSubTab::Loops => {
                let idx = self.selected_stage_idx;
                let roles = self.roles_map();
                let Some(lp) = self.active_loop_mut() else {
                    return;
                };
                if lp.stages.len() < 2 {
                    return;
                }
                let target = (idx as isize + delta).clamp(0, lp.stages.len() as isize - 1) as usize;
                if target != idx {
                    lp.stages.swap(idx, target);
                    lp.dirty = true;
                    lp.revalidate(&roles);
                    self.selected_stage_idx = target;
                    self.status_message = Some(format!("Stage moved to position {}.", target + 1));
                }
            }
            WorkflowSubTab::Blocks => {}
        }
    }

    fn reorder_selected_check(&mut self, delta: isize) {
        if self.sub_tab != WorkflowSubTab::Loops {
            return;
        }
        let stage_idx = self.selected_stage_idx;
        let check_idx = self.inspector_field_idx.saturating_sub(10);
        let roles = self.roles_map();
        let Some(lp) = self.active_loop_mut() else {
            return;
        };
        let Some(st) = lp.stages.get_mut(stage_idx) else {
            return;
        };
        if !st.is_gate || st.checks.len() < 2 || check_idx >= st.checks.len() {
            return;
        }
        let target = (check_idx as isize + delta).clamp(0, st.checks.len() as isize - 1) as usize;
        if target != check_idx {
            st.checks.swap(check_idx, target);
            lp.dirty = true;
            lp.revalidate(&roles);
            self.inspector_field_idx = 10 + target;
        }
    }

    fn open_toml_modal(&mut self) {
        let content = match self.sub_tab {
            WorkflowSubTab::Workflows => self
                .active_workflow()
                .map(|w| w.to_toml())
                .unwrap_or_else(|| "# No workflow selected".to_string()),
            WorkflowSubTab::Loops => self
                .active_loop()
                .map(|l| l.to_toml())
                .unwrap_or_else(|| "# Nenhum Loop carregado".to_string()),
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::GateTemplate(idx)) => self
                        .gate_templates
                        .get(*idx)
                        .and_then(|g| serialize_gate_template(&g.template).ok())
                        .unwrap_or_default(),
                    Some(BlocoEntry::Role(idx)) => self
                        .roles
                        .get(*idx)
                        .map(|r| r.content.clone())
                        .unwrap_or_default(),
                    None => "# Nenhum bloco selecionado".to_string(),
                }
            }
        };
        self.toml_modal_content = content;
        self.toml_modal_title = " TOML Preview (read-only) [Esc/v] ".to_string();
        self.toml_modal_scroll = 0;
        self.input_mode = InputMode::TomlModal;
    }

    fn save_workflow(&mut self) {
        let Some(wf) = self.active_workflow() else {
            return;
        };
        if wf.legacy {
            self.status_message = Some("Legacy loop file: cannot save as workflow.".to_string());
            return;
        }
        if let Err(e) = wf.to_pipeline_definition() {
            self.status_message = Some(format!("Invalid workflow: {e}"));
            return;
        }
        let raw = wf.to_toml();
        let name = wf.name.clone();
        let result =
            ensure_dir_no_symlink(&self.repo_root, &[".loops", "workflows"]).and_then(|dir| {
                let path = dir.join(format!("{name}.toml"));
                atomic_write_no_symlink(&path, &raw, 0o644)?;
                Ok(path)
            });
        match result {
            Ok(path) => {
                if let Some(wf) = self.active_workflow_mut() {
                    wf.path = path.clone();
                    wf.dirty = false;
                }
                self.status_message = Some(format!("Workflow saved to {}", path.display()));
            }
            Err(err) => self.status_message = Some(format!("Failed to save Workflow: {err}")),
        }
    }

    fn save_active_item(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => self.save_workflow(),
            WorkflowSubTab::Loops => {
                let Some(lp) = self.loops.get(self.active_loop_idx) else {
                    return;
                };
                if lp.origin == ItemOrigin::Preset {
                    self.confirm_prompt = Some((
                        format!(
                            "Preset '{}' will be copied to .loops/loops/{}.toml. Confirm? [y/N]",
                            lp.name, lp.name
                        ),
                        ConfirmAction::CopyPresetLoopToRepo(self.active_loop_idx),
                    ));
                    self.input_mode = InputMode::ConfirmModal;
                    return;
                }
                let toml_str = lp.to_toml();
                let name = lp.name.clone();
                match ensure_dir_no_symlink(&self.repo_root, &[".loops", "loops"]).and_then(|dir| {
                    let path = dir.join(format!("{name}.toml"));
                    atomic_write_no_symlink(&path, &toml_str, 0o644)?;
                    Ok(path)
                }) {
                    Ok(path) => {
                        if let Some(lp_mut) = self.loops.get_mut(self.active_loop_idx) {
                            lp_mut.path = Some(path.clone());
                            lp_mut.origin = ItemOrigin::Repo;
                            lp_mut.dirty = false;
                        }
                        self.status_message = Some(format!("Loop saved to {}", path.display()));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Failed to save Loop: {err}"));
                    }
                }
            }
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                if let Some(BlocoEntry::GateTemplate(idx)) = entries.get(self.selected_bloco_idx) {
                    let Some(item) = self.gate_templates.get(*idx) else {
                        return;
                    };
                    match serialize_gate_template(&item.template) {
                        Ok(raw) => {
                            let name = item.template.name.clone();
                            match ensure_dir_no_symlink(&self.repo_root, &[".loops", "gates"])
                                .and_then(|dir| {
                                    let path = dir.join(format!("{name}.toml"));
                                    atomic_write_no_symlink(&path, &raw, 0o644)?;
                                    Ok(path)
                                }) {
                                Ok(path) => {
                                    if let Some(m) = self.gate_templates.get_mut(*idx) {
                                        m.path = path.clone();
                                        m.origin = ItemOrigin::Repo;
                                        m.dirty = false;
                                    }
                                    self.status_message =
                                        Some(format!("Gate Template saved to {}", path.display()));
                                }
                                Err(err) => {
                                    self.status_message =
                                        Some(format!("Failed to save template: {err}"));
                                }
                            }
                        }
                        Err(err) => {
                            self.status_message = Some(format!("Invalid template: {err}"));
                        }
                    }
                }
            }
        }
    }

    fn start_create_new(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => self.begin_text_edit(
                "New Workflow (slug [a-z0-9-]+):".to_string(),
                String::new(),
                EditTarget::NewWorkflowName,
            ),
            WorkflowSubTab::Loops => {
                self.begin_text_edit(
                    "New Loop (slug [a-z0-9-]+):".to_string(),
                    String::new(),
                    EditTarget::NewLoopName,
                );
            }
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::GateTemplate(_)) => {
                        self.begin_text_edit(
                            "New Gate Template (slug [a-z0-9-]+):".to_string(),
                            String::new(),
                            EditTarget::NewGateName,
                        );
                    }
                    _ => {
                        self.begin_text_edit(
                            "New Role (slug [a-z0-9-]+, <= 32):".to_string(),
                            String::new(),
                            EditTarget::NewRoleName,
                        );
                    }
                }
            }
        }
    }

    fn start_add_item(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {
                let first_loop = self.loops.first().map(|l| l.name.clone());
                let Some(wf) = self.active_workflow_mut() else {
                    return;
                };
                if wf.legacy {
                    return;
                }
                let mut step = WorkflowStepDraft::default();
                if let Some(name) = first_loop {
                    step.loop_name = name;
                }
                let mut n = wf.steps.len() + 1;
                while wf.steps.iter().any(|s| s.id == format!("step-{n}")) {
                    n += 1;
                }
                step.id = format!("step-{n}");
                wf.steps.push(step);
                wf.dirty = true;
                self.selected_step_idx = wf.steps.len() - 1;
            }
            WorkflowSubTab::Loops => {
                if self.active_loop().is_none() {
                    return;
                }
                self.option_picker = Some(OptionPicker {
                    title: "Add Stage".to_string(),
                    options: vec![
                        "LLM Stage (Role)".to_string(),
                        "Gate Stage (Empty)".to_string(),
                        "Gate Stage (From Template)".to_string(),
                    ],
                    selected: 0,
                    kind: OptionPickerKind::LoopAddStageKind,
                });
                self.input_mode = InputMode::SelectingOption;
            }
            WorkflowSubTab::Blocks => {
                self.begin_text_edit(
                    "New Gate Template (slug [a-z0-9-]+):".to_string(),
                    String::new(),
                    EditTarget::NewGateName,
                );
            }
        }
    }

    fn request_delete_item(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {
                let idx = self.selected_step_idx;
                let Some(wf) = self.active_workflow() else {
                    return;
                };
                if wf.steps.len() <= 1 {
                    self.status_message = Some("A workflow needs at least one step.".to_string());
                    return;
                }
                if let Some(st) = wf.steps.get(idx) {
                    self.confirm_prompt = Some((
                        format!("Remove Step '{}'? [y/N]", st.id),
                        ConfirmAction::DeleteWorkflowStep(idx),
                    ));
                    self.input_mode = InputMode::ConfirmModal;
                }
            }
            WorkflowSubTab::Loops => {
                let Some(lp) = self.active_loop() else {
                    return;
                };
                let idx = self.selected_stage_idx;
                if let Some(st) = lp.stages.get(idx) {
                    self.confirm_prompt = Some((
                        format!("Remove Stage '{}'? [y/N]", st.id),
                        ConfirmAction::DeleteLoopStage(idx),
                    ));
                    self.input_mode = InputMode::ConfirmModal;
                }
            }
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::Role(idx)) => {
                        let Some(role) = self.roles.get(*idx) else {
                            return;
                        };
                        if role.origin == ItemOrigin::BuiltIn {
                            self.status_message =
                                Some("Pure built-in Role cannot be removed.".to_string());
                            return;
                        }
                        let referencing: Vec<String> = self
                            .loops
                            .iter()
                            .filter(|l| {
                                l.origin != ItemOrigin::Preset
                                    && l.stages.iter().any(|s| !s.is_gate && s.role == role.name)
                            })
                            .map(|l| l.name.clone())
                            .collect();
                        if !referencing.is_empty() {
                            self.status_message = Some(format!(
                                "Role '{}' referenced by Loops: {}",
                                role.name,
                                referencing.join(", ")
                            ));
                            return;
                        }
                        self.confirm_prompt = Some((
                            format!("Remove Role '{}'? [y/N]", role.name),
                            ConfirmAction::DeleteRole(*idx),
                        ));
                        self.input_mode = InputMode::ConfirmModal;
                    }
                    Some(BlocoEntry::GateTemplate(idx)) => {
                        if let Some(tpl) = self.gate_templates.get(*idx) {
                            self.confirm_prompt = Some((
                                format!("Remove Gate Template '{}'? [y/N]", tpl.template.name),
                                ConfirmAction::DeleteGateTemplate(*idx),
                            ));
                            self.input_mode = InputMode::ConfirmModal;
                        }
                    }
                    None => {}
                }
            }
        }
    }

    fn request_open_in_editor(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {}
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                if let Some(BlocoEntry::Role(idx)) = entries.get(self.selected_bloco_idx) {
                    let Some(role) = self.roles.get(*idx).cloned() else {
                        return;
                    };
                    let path = if role.origin == ItemOrigin::Repo {
                        role.path.unwrap_or_else(|| {
                            self.repo_root
                                .join(".loops")
                                .join("roles")
                                .join(format!("{}.md", role.name))
                        })
                    } else {
                        match ensure_dir_no_symlink(&self.repo_root, &[".loops", "roles"]).and_then(
                            |dir| {
                                let p = dir.join(format!("{}.md", role.name));
                                atomic_write_no_symlink(&p, &role.content, 0o644)?;
                                Ok(p)
                            },
                        ) {
                            Ok(p) => {
                                self.status_message = Some(format!(
                                    "Role '{}' copied to {} before editing.",
                                    role.name,
                                    p.display()
                                ));
                                self.load_roles();
                                p
                            }
                            Err(err) => {
                                self.status_message = Some(format!("Falha ao copiar role: {err}"));
                                return;
                            }
                        }
                    };
                    self.pending_editor = Some(PendingEditorRequest {
                        path,
                        reload_target: EditorReloadTarget::Role { name: role.name },
                    });
                }
            }
            WorkflowSubTab::Loops => {}
        }
    }

    pub fn complete_editor_request(&mut self, req: PendingEditorRequest, result: Result<()>) {
        match result {
            Ok(()) => match req.reload_target {
                EditorReloadTarget::Role { name } => {
                    self.load_roles();
                    let roles_map = self.roles_map();
                    for lp in &mut self.loops {
                        lp.revalidate(&roles_map);
                    }
                    self.status_message = Some(format!("Role '{name}' recarregado e revalidado."));
                }
                EditorReloadTarget::WorkflowStepInputFile { wf_idx, step_idx } => {
                    if let Some(wf) = self.workflows.get_mut(wf_idx) {
                        if let Some(step) = wf.steps.get(step_idx) {
                            self.status_message = Some(format!(
                                "Arquivo '{}' atualizado para Step '{}'.",
                                step.input_file, step.id
                            ));
                        }
                    }
                }
                EditorReloadTarget::WorkflowStepInlinePrompt {
                    wf_idx,
                    step_idx,
                    temp_path,
                } => {
                    if let Ok(content) = fs::read_to_string(&temp_path) {
                        if let Some(wf) = self.workflows.get_mut(wf_idx) {
                            if let Some(step) = wf.steps.get_mut(step_idx) {
                                step.prompt = content;
                                wf.dirty = true;
                                self.status_message = Some(format!(
                                    "Prompt do Step '{}' atualizado a partir do $EDITOR.",
                                    step.id
                                ));
                            }
                        }
                    }
                    let _ = fs::remove_file(&temp_path);
                }
            },
            Err(err) => {
                self.status_message = Some(format!("Erro no $EDITOR: {err}"));
            }
        }
    }

    fn trigger_run(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {
                let Some(wf) = self.active_workflow() else {
                    self.status_message = Some("No Workflow selected.".to_string());
                    return;
                };
                if wf.legacy {
                    self.status_message =
                        Some("Execution blocked: legacy loop file, not a workflow".to_string());
                    return;
                }
                if let Some(err) = self.workflow_validation_report().errors.first() {
                    self.status_message = Some(format!("Execution blocked: {}", err.message));
                    return;
                }
                if wf.dirty {
                    self.status_message =
                        Some("Workflow has unsaved changes: save first (s)".to_string());
                    return;
                }
                let name = wf.name.clone();
                self.status_message = None;
                self.confirm_prompt = Some((
                    format!(
                        "Run workflow {name}? A new branch workflow/{name}-<run-id> is created; your current branch is not touched. [y/N]"
                    ),
                    ConfirmAction::RunWorkflow(name),
                ));
                self.input_mode = InputMode::ConfirmModal;
            }
            WorkflowSubTab::Loops => {
                let Some(lp) = self.active_loop() else {
                    self.status_message = Some("No Loop selected.".to_string());
                    return;
                };
                if !lp.validation.is_ok() {
                    let first = lp
                        .validation
                        .errors
                        .first()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "validation error".to_string());
                    self.status_message = Some(format!("Execution blocked: {first}"));
                    return;
                }
                if lp.dirty {
                    self.status_message =
                        Some("Loop has unsaved changes: save first (s)".to_string());
                    return;
                }
                let loop_name = lp.name.clone();
                self.status_message = None;
                self.run_modal = Some(RunModal {
                    loop_name,
                    use_file: false,
                    input: TextInput::new(),
                });
                self.input_mode = InputMode::RunModal;
            }
            WorkflowSubTab::Blocks => {}
        }
    }

    fn handle_run_modal_key(&mut self, key: KeyEvent) {
        const INNER_WIDTH: usize = 60;
        match key.code {
            KeyCode::Esc => {
                self.run_modal = None;
                self.input_mode = InputMode::Normal;
                self.status_message = Some("Run cancelled.".to_string());
            }
            KeyCode::Tab => {
                if let Some(m) = self.run_modal.as_mut() {
                    m.use_file = !m.use_file;
                }
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.submit_run_modal();
            }
            _ => {
                if let Some(m) = self.run_modal.as_mut() {
                    m.input.handle_key(key, INNER_WIDTH);
                }
            }
        }
    }

    fn submit_run_modal(&mut self) {
        let Some(modal) = self.run_modal.as_ref() else {
            self.input_mode = InputMode::Normal;
            return;
        };
        let text = modal.input.text().trim().to_string();
        if text.is_empty() {
            self.status_message = Some(if modal.use_file {
                "Input file path is empty.".to_string()
            } else {
                "Prompt is empty.".to_string()
            });
            return;
        }
        // Re-validate against the current loop state before launching.
        let Some(lp) = self.loops.iter().find(|l| l.name == modal.loop_name) else {
            self.status_message = Some("No Loop selected.".to_string());
            return;
        };
        if let Some(err) = lp.validation.errors.first() {
            self.status_message = Some(format!("Execution blocked: {}", err.message));
            self.run_modal = None;
            self.input_mode = InputMode::Normal;
            return;
        }
        if lp.dirty {
            self.status_message = Some("Loop has unsaved changes: save first (s)".to_string());
            self.run_modal = None;
            self.input_mode = InputMode::Normal;
            return;
        }
        let args = if modal.use_file {
            launch::run_input_file_args(&modal.loop_name, &text)
        } else {
            launch::run_prompt_args(&modal.loop_name, &text)
        };
        let name = modal.loop_name.clone();
        self.status_message = Some(match self.spawner.spawn(&self.repo_root, &args) {
            Ok(()) => format!("Loop '{name}' launched"),
            Err(e) => format!("Failed to launch loop: {e}"),
        });
        self.run_modal = None;
        self.input_mode = InputMode::Normal;
    }

    fn render_run_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(modal) = self.run_modal.as_ref() else {
            return;
        };
        let popup = centered_rect(65, 50, area);
        frame.render_widget(Clear, popup);
        let inner_width = popup.width.saturating_sub(2) as usize;
        let visible = popup.height.saturating_sub(4) as usize;
        let mut input = modal.input.clone();
        let mut lines = vec![
            Line::from(format!(
                "Mode: {}  (Tab to switch)",
                if modal.use_file {
                    "input file"
                } else {
                    "prompt"
                }
            )),
            Line::from(""),
        ];
        lines.extend(input.render_lines(
            inner_width,
            visible,
            true,
            if modal.use_file {
                "path/to/input.md"
            } else {
                "Prompt…"
            },
            theme,
        ));
        let para = Paragraph::new(lines).block(
            Block::default()
                .title(format!(" Run Loop: {} ", modal.loop_name))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focus)),
        );
        frame.render_widget(para, popup);
    }

    fn begin_text_edit(&mut self, label: String, initial: String, target: EditTarget) {
        self.text_input_label = label;
        self.text_input_buf = initial;
        self.edit_target = Some(target);
        self.input_mode = InputMode::EditingText;
    }

    fn inspector_field_count(&self) -> usize {
        match self.sub_tab {
            WorkflowSubTab::Workflows => 0,
            WorkflowSubTab::Loops => {
                let stage_fields = self
                    .active_loop()
                    .and_then(|l| l.stages.get(self.selected_stage_idx))
                    .map(|s| if s.is_gate { 10 + s.checks.len() } else { 10 })
                    .unwrap_or(0);
                7 + stage_fields
            }
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::GateTemplate(idx)) => self
                        .gate_templates
                        .get(*idx)
                        .map(|g| 7 + g.template.checks.len())
                        .unwrap_or(0),
                    _ => 0,
                }
            }
        }
    }

    fn activate_inspector_field(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Workflows => {}
            WorkflowSubTab::Loops => self.activate_loop_field(),
            WorkflowSubTab::Blocks => self.activate_bloco_field(),
        }
    }

    fn activate_loop_field(&mut self) {
        let Some(lp) = self.active_loop().cloned() else {
            return;
        };
        let roles = self.roles_map();
        match self.inspector_field_idx {
            0 => self.begin_text_edit(
                "Loop name:".to_string(),
                lp.name,
                EditTarget::LoopGlobalName,
            ),
            1 => self.begin_text_edit(
                "Loop description:".to_string(),
                lp.description,
                EditTarget::LoopGlobalDescription,
            ),
            2 => self.begin_text_edit(
                "max_cycles (1..=20):".to_string(),
                lp.max_cycles.to_string(),
                EditTarget::LoopGlobalMaxCycles,
            ),
            3 => self.begin_text_edit(
                "stage_timeout_secs:".to_string(),
                lp.stage_timeout_secs.to_string(),
                EditTarget::LoopGlobalStageTimeout,
            ),
            4 => self.begin_text_edit(
                "stall_secs:".to_string(),
                lp.stall_secs.to_string(),
                EditTarget::LoopGlobalStallSecs,
            ),
            5 => self.begin_text_edit(
                "tool_stall_secs:".to_string(),
                lp.tool_stall_secs.to_string(),
                EditTarget::LoopGlobalToolStallSecs,
            ),
            6 => self.begin_text_edit(
                "max_duration_secs:".to_string(),
                lp.max_duration_secs.to_string(),
                EditTarget::LoopGlobalMaxDuration,
            ),
            idx => {
                let stage_idx = self.selected_stage_idx;
                let Some(st) = lp.stages.get(stage_idx).cloned() else {
                    return;
                };
                let rel = idx - 7;
                if st.is_gate {
                    match rel {
                        0 => self.begin_text_edit(
                            "Stage id:".to_string(),
                            st.id,
                            EditTarget::StageId(stage_idx),
                        ),
                        1 => {
                            self.option_picker = Some(OptionPicker {
                                title: "gate_mode".to_string(),
                                options: vec!["fail_fast".to_string(), "collect_all".to_string()],
                                selected: if st.gate_mode == GateMode::FailFast {
                                    0
                                } else {
                                    1
                                },
                                kind: OptionPickerKind::StageGateMode(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        2 => {
                            if let Some(lp_mut) = self.active_loop_mut() {
                                if let Some(s) = lp_mut.stages.get_mut(stage_idx) {
                                    s.expect_fail = !s.expect_fail;
                                    lp_mut.dirty = true;
                                    lp_mut.revalidate(&roles);
                                }
                            }
                        }
                        3 => self.begin_text_edit(
                            "timeout_secs (empty = default):".to_string(),
                            st.timeout_secs.map(|v| v.to_string()).unwrap_or_default(),
                            EditTarget::StageTimeout(stage_idx),
                        ),
                        4 => self.begin_text_edit(
                            "writes (output file):".to_string(),
                            st.writes.unwrap_or_default(),
                            EditTarget::StageWrites(stage_idx),
                        ),
                        5 => {
                            if let Some(lp_mut) = self.active_loop_mut() {
                                if let Some(s) = lp_mut.stages.get_mut(stage_idx) {
                                    s.edits = !s.edits;
                                    lp_mut.dirty = true;
                                    lp_mut.revalidate(&roles);
                                }
                            }
                        }
                        6 => self.open_transition_picker(stage_idx, TransitionField::OnPass, true),
                        7 => self.open_transition_picker(stage_idx, TransitionField::OnFail, false),
                        8 => self.begin_text_edit(
                            "Add check (command):".to_string(),
                            String::new(),
                            EditTarget::StageAddCheck(stage_idx),
                        ),
                        9 => {
                            if let Some(lp_mut) = self.active_loop_mut() {
                                if let Some(s) = lp_mut.stages.get_mut(stage_idx) {
                                    if s.checks.len() > 1 {
                                        s.checks.pop();
                                        lp_mut.dirty = true;
                                        lp_mut.revalidate(&roles);
                                    }
                                }
                            }
                        }
                        c => {
                            let check_idx = c - 10;
                            if let Some(cmd) = st.checks.get(check_idx).cloned() {
                                self.begin_text_edit(
                                    format!("Edit check[{}]:", check_idx + 1),
                                    cmd,
                                    EditTarget::StageEditCheck(stage_idx, check_idx),
                                );
                            }
                        }
                    }
                } else {
                    match rel {
                        0 => self.begin_text_edit(
                            "Stage id:".to_string(),
                            st.id,
                            EditTarget::StageId(stage_idx),
                        ),
                        1 => {
                            let options: Vec<String> =
                                self.roles.iter().map(|r| r.name.clone()).collect();
                            let selected = options.iter().position(|r| r == &st.role).unwrap_or(0);
                            self.option_picker = Some(OptionPicker {
                                title: "Select Role".to_string(),
                                options,
                                selected,
                                kind: OptionPickerKind::StageRole(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        2 => {
                            let options = vec![
                                "(inherit default)".to_string(),
                                "claude".to_string(),
                                "agy".to_string(),
                                "opencode".to_string(),
                                "pi".to_string(),
                            ];
                            let selected = match st.provider {
                                None => 0,
                                Some(Provider::Claude) => 1,
                                Some(Provider::Agy) => 2,
                                Some(Provider::Opencode) => 3,
                                Some(Provider::Pi) => 4,
                            };
                            self.option_picker = Some(OptionPicker {
                                title: "Provider".to_string(),
                                options,
                                selected,
                                kind: OptionPickerKind::StageProvider(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        3 => self.begin_text_edit(
                            "Model (empty = role default):".to_string(),
                            st.model.unwrap_or_default(),
                            EditTarget::StageModel(stage_idx),
                        ),
                        4 => {
                            let mut suggestions =
                                vec!["input.md".to_string(), "current.diff".to_string()];
                            for prev in &lp.stages[..stage_idx] {
                                if let Some(w) = &prev.writes {
                                    if !suggestions.contains(w) {
                                        suggestions.push(w.clone());
                                    }
                                }
                            }
                            suggestions.push("<type custom...>".to_string());
                            self.option_picker = Some(OptionPicker {
                                title: "Add to reads".to_string(),
                                options: suggestions,
                                selected: 0,
                                kind: OptionPickerKind::StageAddRead(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        5 => {
                            if !st.reads.is_empty() {
                                self.option_picker = Some(OptionPicker {
                                    title: "Remove from reads".to_string(),
                                    options: st.reads,
                                    selected: 0,
                                    kind: OptionPickerKind::StageRemoveRead(stage_idx),
                                });
                                self.input_mode = InputMode::SelectingOption;
                            }
                        }
                        6 => self.begin_text_edit(
                            "writes (empty = none):".to_string(),
                            st.writes.unwrap_or_default(),
                            EditTarget::StageWrites(stage_idx),
                        ),
                        7 => {
                            if let Some(lp_mut) = self.active_loop_mut() {
                                if let Some(s) = lp_mut.stages.get_mut(stage_idx) {
                                    s.edits = !s.edits;
                                    lp_mut.dirty = true;
                                    lp_mut.revalidate(&roles);
                                }
                            }
                        }
                        8 => {
                            if let Some(lp_mut) = self.active_loop_mut() {
                                let first_id = lp_mut.stages.first().map(|f| f.id.clone());
                                if let Some(s) = lp_mut.stages.get_mut(stage_idx) {
                                    s.verdict_gate = !s.verdict_gate;
                                    if s.verdict_gate {
                                        if s.on_pass.is_none() {
                                            s.on_pass = Some("done".to_string());
                                        }
                                        if s.on_retry.is_none() {
                                            s.on_retry = first_id;
                                        }
                                        s.next = None;
                                    } else {
                                        if s.next.is_none() {
                                            s.next = Some("done".to_string());
                                        }
                                        s.on_pass = None;
                                        s.on_retry = None;
                                    }
                                    lp_mut.dirty = true;
                                    lp_mut.revalidate(&roles);
                                }
                            }
                        }
                        9 => {
                            if st.verdict_gate {
                                self.open_transition_picker(
                                    stage_idx,
                                    TransitionField::OnPass,
                                    true,
                                );
                            } else {
                                self.open_transition_picker(stage_idx, TransitionField::Next, true);
                            }
                        }
                        _ => {
                            if st.verdict_gate {
                                self.open_transition_picker(
                                    stage_idx,
                                    TransitionField::OnRetry,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn open_transition_picker(
        &mut self,
        stage_idx: usize,
        field: TransitionField,
        allow_done: bool,
    ) {
        let Some(lp) = self.active_loop() else {
            return;
        };
        let mut options: Vec<String> = lp.stages.iter().map(|s| s.id.clone()).collect();
        if allow_done {
            options.push("done".to_string());
        }
        self.option_picker = Some(OptionPicker {
            title: "Transition target".to_string(),
            options,
            selected: 0,
            kind: OptionPickerKind::StageTransition { stage_idx, field },
        });
        self.input_mode = InputMode::SelectingOption;
    }

    fn activate_bloco_field(&mut self) {
        let entries = self.bloco_entries();
        let Some(BlocoEntry::GateTemplate(idx)) = entries.get(self.selected_bloco_idx) else {
            return;
        };
        let idx = *idx;
        let Some(item) = self.gate_templates.get(idx).cloned() else {
            return;
        };
        match self.inspector_field_idx {
            0 => self.begin_text_edit(
                "Gate Template name:".to_string(),
                item.template.name,
                EditTarget::GateTemplateName(idx),
            ),
            1 => self.begin_text_edit(
                "Description:".to_string(),
                item.template.description,
                EditTarget::GateTemplateDescription(idx),
            ),
            2 => {
                self.option_picker = Some(OptionPicker {
                    title: "gate_mode".to_string(),
                    options: vec!["fail_fast".to_string(), "collect_all".to_string()],
                    selected: if item.template.gate_mode == GateMode::FailFast {
                        0
                    } else {
                        1
                    },
                    kind: OptionPickerKind::GateTemplateMode(idx),
                });
                self.input_mode = InputMode::SelectingOption;
            }
            3 => {
                if let Some(m) = self.gate_templates.get_mut(idx) {
                    m.template.expect_fail = !m.template.expect_fail;
                    m.dirty = true;
                }
            }
            4 => self.begin_text_edit(
                "timeout_secs (empty = default):".to_string(),
                item.template
                    .timeout_secs
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                EditTarget::GateTemplateTimeout(idx),
            ),
            5 => self.begin_text_edit(
                "writes (optional):".to_string(),
                item.template.writes.unwrap_or_default(),
                EditTarget::GateTemplateWrites(idx),
            ),
            6 => self.begin_text_edit(
                "Adicionar check:".to_string(),
                String::new(),
                EditTarget::GateTemplateAddCheck(idx),
            ),
            c => {
                let check_idx = c - 7;
                if let Some(cmd) = item.template.checks.get(check_idx).cloned() {
                    self.begin_text_edit(
                        format!("Editar check[{}]:", check_idx + 1),
                        cmd,
                        EditTarget::GateTemplateEditCheck(idx, check_idx),
                    );
                }
            }
        }
    }

    fn apply_edit_target(&mut self, target: EditTarget, val: String) {
        let roles = self.roles_map();
        match target {
            EditTarget::NewWorkflowName => {
                let slug = val.trim().to_string();
                if !is_valid_slug(&slug, MAX_PIPELINE_NAME_LEN) {
                    self.status_message = Some(format!("Invalid slug '{slug}'."));
                    return;
                }
                let path = self
                    .repo_root
                    .join(".loops")
                    .join("workflows")
                    .join(format!("{slug}.toml"));
                let draft = WorkflowFileDraft {
                    name: slug.clone(),
                    description: String::new(),
                    path,
                    steps: vec![WorkflowStepDraft::default()],
                    dirty: true,
                    run_state: None,
                    legacy: false,
                };
                self.workflows.push(draft);
                self.active_workflow_idx = self.workflows.len() - 1;
                self.selected_step_idx = 0;
                self.status_message =
                    Some(format!("Workflow '{slug}' created (press 's' to save)."));
            }
            EditTarget::NewLoopName => {
                let slug = val.trim().to_string();
                if !is_valid_slug(&slug, 48) {
                    self.status_message = Some(format!("Invalid slug '{slug}'."));
                    return;
                }
                let mut draft = LoopFileDraft {
                    name: slug.clone(),
                    description: String::new(),
                    max_cycles: 3,
                    stage_timeout_secs: 1800,
                    stall_secs: 600,
                    tool_stall_secs: 1200,
                    max_duration_secs: 7200,
                    stages: vec![StageDraft::new_llm("implement")],
                    origin: ItemOrigin::Repo,
                    path: Some(
                        self.repo_root
                            .join(".loops")
                            .join("loops")
                            .join(format!("{slug}.toml")),
                    ),
                    dirty: true,
                    raw_toml: String::new(),
                    validation: LoopValidationReport::default(),
                };
                draft.revalidate(&roles);
                self.loops.push(draft);
                self.active_loop_idx = self.loops.len() - 1;
                self.selected_stage_idx = 0;
                self.status_message = Some(format!("Loop '{slug}' criado."));
            }
            EditTarget::WorkflowStepId(idx) => {
                let id = val.trim().to_string();
                if !is_valid_slug(&id, 48) {
                    self.status_message = Some(format!("Invalid step id '{id}'."));
                    return;
                }
                if let Some(wf) = self.active_workflow_mut() {
                    if wf
                        .steps
                        .iter()
                        .enumerate()
                        .any(|(i, s)| i != idx && s.id == id)
                    {
                        self.status_message = Some(format!("Step id '{id}' already exists."));
                        return;
                    }
                    if let Some(s) = wf.steps.get_mut(idx) {
                        s.id = id;
                        wf.dirty = true;
                    }
                }
            }
            EditTarget::WorkflowStepPrompt(idx) => {
                if let Some(wf) = self.active_workflow_mut() {
                    if let Some(s) = wf.steps.get_mut(idx) {
                        s.prompt = val;
                        wf.dirty = true;
                    }
                }
            }
            EditTarget::WorkflowStepInputFile(idx) => {
                if let Some(wf) = self.active_workflow_mut() {
                    if let Some(s) = wf.steps.get_mut(idx) {
                        s.input_file = val.trim().to_string();
                        wf.dirty = true;
                    }
                }
            }
            EditTarget::LoopGlobalName => {
                if let Some(lp) = self.active_loop_mut() {
                    lp.name = val.trim().to_string();
                    lp.dirty = true;
                    lp.revalidate(&roles);
                }
            }
            EditTarget::LoopGlobalDescription => {
                if let Some(lp) = self.active_loop_mut() {
                    lp.description = val;
                    lp.dirty = true;
                    lp.revalidate(&roles);
                }
            }
            EditTarget::LoopGlobalMaxCycles => {
                if let Ok(n) = val.trim().parse::<u32>() {
                    if let Some(lp) = self.active_loop_mut() {
                        lp.max_cycles = n;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::LoopGlobalStageTimeout => {
                if let Ok(n) = val.trim().parse::<u64>() {
                    if let Some(lp) = self.active_loop_mut() {
                        lp.stage_timeout_secs = n;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::LoopGlobalStallSecs => {
                if let Ok(n) = val.trim().parse::<u64>() {
                    if let Some(lp) = self.active_loop_mut() {
                        lp.stall_secs = n;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::LoopGlobalToolStallSecs => {
                if let Ok(n) = val.trim().parse::<u64>() {
                    if let Some(lp) = self.active_loop_mut() {
                        lp.tool_stall_secs = n;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::LoopGlobalMaxDuration => {
                if let Ok(n) = val.trim().parse::<u64>() {
                    if let Some(lp) = self.active_loop_mut() {
                        lp.max_duration_secs = n;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::StageId(idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(st) = lp.stages.get_mut(idx) {
                        st.id = val.trim().to_string();
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::StageModel(idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(st) = lp.stages.get_mut(idx) {
                        let trimmed = val.trim().to_string();
                        st.model = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        };
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::StageWrites(idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(st) = lp.stages.get_mut(idx) {
                        let trimmed = val.trim().to_string();
                        st.writes = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        };
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::StageTimeout(idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(st) = lp.stages.get_mut(idx) {
                        let trimmed = val.trim();
                        st.timeout_secs = if trimmed.is_empty() {
                            None
                        } else {
                            trimmed.parse::<u64>().ok()
                        };
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            EditTarget::StageAddCheck(idx) => {
                let cmd = val.trim().to_string();
                if !cmd.is_empty() {
                    if let Some(lp) = self.active_loop_mut() {
                        if let Some(st) = lp.stages.get_mut(idx) {
                            st.checks.push(cmd);
                            lp.dirty = true;
                            lp.revalidate(&roles);
                        }
                    }
                }
            }
            EditTarget::StageEditCheck(stage_idx, check_idx) => {
                let cmd = val.trim().to_string();
                if !cmd.is_empty() {
                    if let Some(lp) = self.active_loop_mut() {
                        if let Some(st) = lp.stages.get_mut(stage_idx) {
                            if let Some(c) = st.checks.get_mut(check_idx) {
                                *c = cmd;
                                lp.dirty = true;
                                lp.revalidate(&roles);
                            }
                        }
                    }
                }
            }
            EditTarget::StageAddRead(idx) => {
                let r = val.trim().to_string();
                if !r.is_empty() {
                    if let Some(lp) = self.active_loop_mut() {
                        if let Some(st) = lp.stages.get_mut(idx) {
                            if !st.reads.contains(&r) {
                                st.reads.push(r);
                                lp.dirty = true;
                                lp.revalidate(&roles);
                            }
                        }
                    }
                }
            }
            EditTarget::NewRoleName => {
                let name = val.trim().to_string();
                if !is_valid_slug(&name, 32) {
                    self.status_message = Some(format!("Invalid role name '{name}'."));
                    return;
                }
                self.option_picker = Some(OptionPicker {
                    title: "Base Agent / Provider".to_string(),
                    options: vec![
                        "claude".to_string(),
                        "agy".to_string(),
                        "opencode".to_string(),
                        "pi".to_string(),
                    ],
                    selected: 0,
                    kind: OptionPickerKind::NewRoleProvider { name },
                });
                self.input_mode = InputMode::SelectingOption;
            }
            EditTarget::NewRoleModel { name, provider } => {
                let model = val.trim().to_string();
                let model_opt = if model.is_empty() { None } else { Some(model) };
                self.option_picker = Some(OptionPicker {
                    title: "Supports verdict_gate?".to_string(),
                    options: vec![
                        "No (default)".to_string(),
                        "Yes (VERDICT: PASS / RETRY)".to_string(),
                    ],
                    selected: 0,
                    kind: OptionPickerKind::NewRoleVerdictGate {
                        name,
                        provider,
                        model: model_opt,
                    },
                });
                self.input_mode = InputMode::SelectingOption;
            }
            EditTarget::NewGateName => {
                let name = val.trim().to_string();
                if !is_valid_slug(&name, 48) {
                    self.status_message = Some(format!("Invalid slug '{name}'."));
                    return;
                }
                let path = self
                    .repo_root
                    .join(".loops")
                    .join("gates")
                    .join(format!("{name}.toml"));
                self.gate_templates.push(GateTemplateItem {
                    template: GateTemplate {
                        name: name.clone(),
                        description: String::new(),
                        gate_mode: GateMode::FailFast,
                        expect_fail: false,
                        checks: vec!["cargo test".to_string()],
                        timeout_secs: None,
                        writes: Some("gate.log".to_string()),
                    },
                    origin: ItemOrigin::Repo,
                    path,
                    dirty: true,
                });
                self.selected_bloco_idx = self.roles.len() + self.gate_templates.len() - 1;
                self.status_message =
                    Some(format!("Template '{name}' created (press 's' to save)."));
            }
            EditTarget::GateTemplateName(idx) => {
                if let Some(g) = self.gate_templates.get_mut(idx) {
                    g.template.name = val.trim().to_string();
                    g.dirty = true;
                }
            }
            EditTarget::GateTemplateDescription(idx) => {
                if let Some(g) = self.gate_templates.get_mut(idx) {
                    g.template.description = val;
                    g.dirty = true;
                }
            }
            EditTarget::GateTemplateTimeout(idx) => {
                if let Some(g) = self.gate_templates.get_mut(idx) {
                    let t = val.trim();
                    g.template.timeout_secs = if t.is_empty() { None } else { t.parse().ok() };
                    g.dirty = true;
                }
            }
            EditTarget::GateTemplateWrites(idx) => {
                if let Some(g) = self.gate_templates.get_mut(idx) {
                    let t = val.trim().to_string();
                    g.template.writes = if t.is_empty() { None } else { Some(t) };
                    g.dirty = true;
                }
            }
            EditTarget::GateTemplateAddCheck(idx) => {
                let cmd = val.trim().to_string();
                if !cmd.is_empty() {
                    if let Some(g) = self.gate_templates.get_mut(idx) {
                        g.template.checks.push(cmd);
                        g.dirty = true;
                    }
                }
            }
            EditTarget::GateTemplateEditCheck(idx, check_idx) => {
                let cmd = val.trim().to_string();
                if !cmd.is_empty() {
                    if let Some(g) = self.gate_templates.get_mut(idx) {
                        if let Some(c) = g.template.checks.get_mut(check_idx) {
                            *c = cmd;
                            g.dirty = true;
                        }
                    }
                }
            }
            EditTarget::ResumeStepPrompt(run_id) => {
                let args = launch::workflow_resume_args(&run_id, Some(&val));
                self.spawn_cli(&args, format!("Resuming run {run_id}"));
            }
        }
    }

    fn apply_option_picker(&mut self, kind: OptionPickerKind, selected: usize, choice: String) {
        let roles = self.roles_map();
        match kind {
            OptionPickerKind::WorkflowStepLoop(step_idx) => {
                if let Some(lp) = self.loops.get(selected) {
                    let loop_name = lp.name.clone();
                    if let Some(wf) = self.active_workflow_mut() {
                        if let Some(s) = wf.steps.get_mut(step_idx) {
                            s.loop_name = loop_name;
                            wf.dirty = true;
                        }
                    }
                }
            }
            OptionPickerKind::WorkflowStepOnEscalate(step_idx) => {
                let pol = match selected {
                    1 => FailurePolicy::Continue,
                    2 => FailurePolicy::Abort,
                    _ => FailurePolicy::Pause,
                };
                if let Some(wf) = self.active_workflow_mut() {
                    if let Some(s) = wf.steps.get_mut(step_idx) {
                        s.on_escalate = pol;
                        wf.dirty = true;
                    }
                }
            }
            OptionPickerKind::WorkflowStepOnError(step_idx) => {
                let pol = match selected {
                    1 => FailurePolicy::Continue,
                    2 => FailurePolicy::Abort,
                    _ => FailurePolicy::Pause,
                };
                if let Some(wf) = self.active_workflow_mut() {
                    if let Some(s) = wf.steps.get_mut(step_idx) {
                        s.on_error = pol;
                        wf.dirty = true;
                    }
                }
            }
            OptionPickerKind::LoopAddStageKind => match selected {
                0 => {
                    if let Some(lp) = self.active_loop_mut() {
                        let id = format!("stage-{}", lp.stages.len() + 1);
                        lp.stages.push(StageDraft::new_llm(&id));
                        lp.dirty = true;
                        lp.revalidate(&roles);
                        self.selected_stage_idx = lp.stages.len() - 1;
                    }
                }
                1 => {
                    if let Some(lp) = self.active_loop_mut() {
                        let id = format!("gate-{}", lp.stages.len() + 1);
                        lp.stages.push(StageDraft::new_gate(&id, None));
                        lp.dirty = true;
                        lp.revalidate(&roles);
                        self.selected_stage_idx = lp.stages.len() - 1;
                    }
                }
                2 => {
                    if self.gate_templates.is_empty() {
                        self.status_message =
                            Some("No Gate Template found in .loops/gates/.".to_string());
                        return;
                    }
                    let options = self
                        .gate_templates
                        .iter()
                        .map(|g| g.template.name.clone())
                        .collect();
                    self.option_picker = Some(OptionPicker {
                        title: "Choose Gate Template".to_string(),
                        options,
                        selected: 0,
                        kind: OptionPickerKind::LoopAddGateFromTemplate,
                    });
                    self.input_mode = InputMode::SelectingOption;
                }
                _ => {}
            },
            OptionPickerKind::LoopAddGateFromTemplate => {
                if let Some(tpl) = self.gate_templates.get(selected).cloned() {
                    if let Some(lp) = self.active_loop_mut() {
                        let id = format!("gate-{}", lp.stages.len() + 1);
                        lp.stages
                            .push(StageDraft::new_gate(&id, Some(&tpl.template)));
                        lp.dirty = true;
                        lp.revalidate(&roles);
                        self.selected_stage_idx = lp.stages.len() - 1;
                    }
                }
            }
            OptionPickerKind::StageRole(stage_idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        s.role = choice;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            OptionPickerKind::StageProvider(stage_idx) => {
                let prov = match selected {
                    1 => Some(Provider::Claude),
                    2 => Some(Provider::Agy),
                    3 => Some(Provider::Opencode),
                    4 => Some(Provider::Pi),
                    _ => None,
                };
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        s.provider = prov;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            OptionPickerKind::StageGateMode(stage_idx) => {
                let mode = if selected == 1 {
                    GateMode::CollectAll
                } else {
                    GateMode::FailFast
                };
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        s.gate_mode = mode;
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            OptionPickerKind::StageTransition { stage_idx, field } => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        match field {
                            TransitionField::Next => s.next = Some(choice),
                            TransitionField::OnPass => s.on_pass = Some(choice),
                            TransitionField::OnRetry => s.on_retry = Some(choice),
                            TransitionField::OnFail => s.on_fail = Some(choice),
                        }
                        lp.dirty = true;
                        lp.revalidate(&roles);
                    }
                }
            }
            OptionPickerKind::StageAddRead(stage_idx) => {
                if choice == "<type custom...>" {
                    self.begin_text_edit(
                        "Artifact name in reads:".to_string(),
                        String::new(),
                        EditTarget::StageAddRead(stage_idx),
                    );
                } else if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        if !s.reads.contains(&choice) {
                            s.reads.push(choice);
                            lp.dirty = true;
                            lp.revalidate(&roles);
                        }
                    }
                }
            }
            OptionPickerKind::StageRemoveRead(stage_idx) => {
                if let Some(lp) = self.active_loop_mut() {
                    if let Some(s) = lp.stages.get_mut(stage_idx) {
                        if selected < s.reads.len() {
                            s.reads.remove(selected);
                            lp.dirty = true;
                            lp.revalidate(&roles);
                        }
                    }
                }
            }
            OptionPickerKind::NewRoleProvider { name } => {
                let provider = choice.parse::<Provider>().unwrap_or(Provider::Claude);
                self.begin_text_edit(
                    format!("Optional model for '{name}' ({provider}) (Enter to skip):"),
                    String::new(),
                    EditTarget::NewRoleModel { name, provider },
                );
            }
            OptionPickerKind::NewRoleVerdictGate {
                name,
                provider,
                model,
            } => {
                let verdict_gate = selected == 1;
                let scaffold = build_role_scaffold(&name, provider, model.as_deref(), verdict_gate);
                if let Some(m) = &model {
                    let spec = format!("{}:{m}", provider.as_str());
                    if let Ok(mc) = parse_model_choice(&spec) {
                        let models_path = self.repo_root.join(".loops").join("models.toml");
                        if let Ok(_dir) = ensure_dir_no_symlink(&self.repo_root, &[".loops"]) {
                            let _ = write_default_in_toml_file(&models_path, &name, &mc, true);
                        }
                    }
                }
                match ensure_dir_no_symlink(&self.repo_root, &[".loops", "roles"]).and_then(|dir| {
                    let path = dir.join(format!("{name}.md"));
                    atomic_write_no_symlink(&path, &scaffold, 0o644)?;
                    Ok(path)
                }) {
                    Ok(path) => {
                        self.load_roles();
                        self.pending_editor = Some(PendingEditorRequest {
                            path,
                            reload_target: EditorReloadTarget::Role { name: name.clone() },
                        });
                        self.status_message =
                            Some(format!("Role '{name}' created and ready for $EDITOR."));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Failed to create Role: {err}"));
                    }
                }
            }
            OptionPickerKind::GateTemplateMode(idx) => {
                if let Some(g) = self.gate_templates.get_mut(idx) {
                    g.template.gate_mode = if selected == 1 {
                        GateMode::CollectAll
                    } else {
                        GateMode::FailFast
                    };
                    g.dirty = true;
                }
            }
        }
    }

    fn execute_confirm_action(&mut self, action: ConfirmAction) {
        let roles = self.roles_map();
        match action {
            ConfirmAction::DeleteWorkflowStep(idx) => {
                let new_len = if let Some(wf) = self.active_workflow_mut() {
                    if idx < wf.steps.len() && wf.steps.len() > 1 {
                        wf.steps.remove(idx);
                        wf.dirty = true;
                        Some(wf.steps.len())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(len) = new_len {
                    if self.selected_step_idx >= len {
                        self.selected_step_idx = len - 1;
                    }
                    self.status_message = Some("Step removed.".to_string());
                }
            }
            ConfirmAction::DeleteLoopStage(idx) => {
                let new_len = if let Some(lp) = self.active_loop_mut() {
                    if idx < lp.stages.len() {
                        lp.stages.remove(idx);
                        lp.dirty = true;
                        lp.revalidate(&roles);
                        Some(lp.stages.len())
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(len) = new_len {
                    if self.selected_stage_idx >= len && len > 0 {
                        self.selected_stage_idx = len - 1;
                    }
                    self.status_message = Some("Stage removed.".to_string());
                }
            }
            ConfirmAction::DeleteRole(idx) => {
                if let Some(role) = self.roles.get(idx).cloned() {
                    if let Some(path) = &role.path {
                        let _ = fs::remove_file(path);
                    }
                    self.load_roles();
                    self.status_message = Some(format!("Role '{}' removed.", role.name));
                }
            }
            ConfirmAction::DeleteGateTemplate(idx) => {
                if let Some(tpl) = self.gate_templates.get(idx).cloned() {
                    let _ = fs::remove_file(&tpl.path);
                    self.load_gate_templates();
                    self.status_message =
                        Some(format!("Template '{}' removed.", tpl.template.name));
                }
            }
            ConfirmAction::RunWorkflow(name) => {
                let args = launch::workflow_run_args(&name);
                self.spawn_cli(&args, format!("Workflow '{name}' launched"));
            }
            ConfirmAction::SkipPausedStep(run_id) => {
                let args = launch::workflow_control_args("skip", &run_id);
                self.spawn_cli(&args, format!("Skipping step of run {run_id}"));
            }
            ConfirmAction::AbortPausedRun(run_id) => {
                let args = launch::workflow_control_args("abort", &run_id);
                self.spawn_cli(&args, format!("Aborting run {run_id}"));
            }
            ConfirmAction::CopyPresetLoopToRepo(idx) => {
                if let Some(lp) = self.loops.get(idx).cloned() {
                    let toml_str = lp.to_toml();
                    if let Ok(dir) = ensure_dir_no_symlink(&self.repo_root, &[".loops", "loops"]) {
                        let path = dir.join(format!("{}.toml", lp.name));
                        if atomic_write_no_symlink(&path, &toml_str, 0o644).is_ok() {
                            if let Some(lp_mut) = self.loops.get_mut(idx) {
                                lp_mut.origin = ItemOrigin::Repo;
                                lp_mut.path = Some(path.clone());
                                lp_mut.dirty = false;
                            }
                            self.status_message =
                                Some(format!("Preset copied and saved to {}", path.display()));
                        }
                    }
                }
            }
        }
    }

    /// Keybindings for the current sub-tab and mode.
    pub fn keybindings(&self) -> KeyContext {
        let sub = match self.sub_tab {
            WorkflowSubTab::Workflows => "Workflows",
            WorkflowSubTab::Loops => "Loops",
            WorkflowSubTab::Blocks => "Blocks",
        };
        let (suffix, section) = match self.input_mode {
            InputMode::EditingText => (
                " — Editing",
                KeySection::new(
                    "Editing",
                    vec![
                        KeyEntry::new("Enter", "Confirm").hint("Confirm"),
                        KeyEntry::new("Backspace", "Delete a character"),
                        KeyEntry::new("Esc", "Cancel").hint("Cancel"),
                    ],
                ),
            ),
            InputMode::SelectingOption => (
                " — Picker",
                KeySection::new(
                    "Picker",
                    vec![
                        KeyEntry::new("↑/↓ j/k", "Choose").hint("Choose"),
                        KeyEntry::new("Enter", "Confirm").hint("Confirm"),
                        KeyEntry::new("Esc", "Cancel").hint("Cancel"),
                    ],
                ),
            ),
            InputMode::ConfirmModal => (
                " — Confirm",
                KeySection::new(
                    "Confirm",
                    vec![
                        KeyEntry::new("y", "Yes").hint("Yes"),
                        KeyEntry::new("N/Esc", "No").hint("No"),
                    ],
                ),
            ),
            InputMode::TomlModal => (
                " — TOML preview",
                KeySection::new(
                    "TOML preview",
                    vec![
                        KeyEntry::new("↑/↓ j/k", "Scroll").hint("Scroll"),
                        KeyEntry::new("Esc/v/q", "Close").hint("Close"),
                    ],
                ),
            ),
            InputMode::EditorModal => (
                " — Editor",
                KeySection::new(
                    "Editor",
                    vec![
                        KeyEntry::new("↑/↓ j/k", "Choose a field").hint("Field"),
                        KeyEntry::new("Enter", "Edit the field").hint("Edit"),
                        KeyEntry::new("J/K", "Reorder the stage (stage editor)"),
                        KeyEntry::new("v", "Preview TOML"),
                        KeyEntry::new("Esc/q", "Close").hint("Close"),
                    ],
                ),
            ),
            InputMode::RunModal => (
                " — Run Loop",
                KeySection::new(
                    "Run Loop",
                    vec![
                        KeyEntry::new("Enter", "Run").hint("Run"),
                        KeyEntry::new("Shift+Enter", "New line"),
                        KeyEntry::new("Tab", "Switch prompt / input file").hint("Mode"),
                        KeyEntry::new("Esc", "Cancel").hint("Cancel"),
                    ],
                ),
            ),
            InputMode::Normal => {
                let mut entries = vec![KeyEntry::new(
                    "1 / 2 / 3",
                    "Switch sub-tab (Workflows / Loops / Blocks)",
                )];
                if self.sub_tab == WorkflowSubTab::Workflows {
                    entries.extend([
                        KeyEntry::new("j/k ↑/↓", "Move selection").hint("Nav"),
                        KeyEntry::new("Tab/Enter/l", "Toggle list / step cards").hint("Steps"),
                        KeyEntry::new("Enter (cards)", "Edit the selected step").hint("Edit"),
                        KeyEntry::new("n", "New workflow").hint("New"),
                        KeyEntry::new("a", "Add a step").hint("Add"),
                        KeyEntry::new("Delete/d", "Remove the step").hint("Del"),
                        KeyEntry::new("J/K", "Reorder steps").hint("Reorder"),
                        KeyEntry::new("s", "Save").hint("Save"),
                        KeyEntry::new("v", "View TOML").hint("TOML"),
                        KeyEntry::new("R", "Run Workflow").hint("Run"),
                    ]);
                    for a in self.available_run_actions() {
                        let (key, desc) = a.label().split_once(' ').unwrap_or((a.label(), ""));
                        entries.push(KeyEntry::new(key.trim_matches(['[', ']']), desc));
                    }
                } else {
                    entries.extend([
                        KeyEntry::new("j/k ↑/↓", "Move selection").hint("Nav"),
                        KeyEntry::new(
                            "Tab/Enter/l",
                            "Open the inspector (Loops: toggle list / stage cards)",
                        )
                        .hint("Inspector"),
                        KeyEntry::new("n", "New").hint("New"),
                        KeyEntry::new("a", "Add").hint("Add"),
                        KeyEntry::new("d", "Delete").hint("Del"),
                        KeyEntry::new("s", "Save").hint("Save"),
                        KeyEntry::new("v", "Preview TOML").hint("TOML"),
                        KeyEntry::new("e", "Edit in $EDITOR").hint("Editor"),
                    ]);
                    if self.sub_tab == WorkflowSubTab::Loops {
                        entries.push(KeyEntry::new("J/K", "Reorder stages").hint("Reorder"));
                        entries.push(KeyEntry::new("-/+", "max_cycles (1..=20)").hint("Cycles"));
                        entries.push(KeyEntry::new("L", "+ LLM Stage").hint("+LLM"));
                        entries.push(KeyEntry::new("G", "+ Gate Stage").hint("+Gate"));
                        entries.push(KeyEntry::new(
                            "Enter (cards)",
                            "Edit the selected stage / loop settings",
                        ));
                        entries.push(KeyEntry::new("R", "Run the selected loop").hint("Run"));
                    } else {
                        entries.push(KeyEntry::new("J/K", "Reorder checks").hint("Reorder"));
                    }
                }
                ("", KeySection::new(sub, entries))
            }
        };
        KeyContext {
            screen: format!("Loops › {sub}{suffix}"),
            tab_sections: vec![section],
        }
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Sub-tabs bar
                Constraint::Min(8),    // List / inspector split
                Constraint::Length(3), // Contextual footer
            ])
            .split(area);

        self.render_sub_tabs(frame, chunks[0], theme, hit_map);

        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(chunks[1]);

        if self.sub_tab == WorkflowSubTab::Workflows {
            self.render_workflows_list(frame, body_chunks[0], theme);
            self.render_workflow_inspector(frame, body_chunks[1], theme);
        } else if self.sub_tab == WorkflowSubTab::Loops {
            self.render_loops_list(frame, body_chunks[0], theme);
            self.render_loop_inspector(frame, body_chunks[1], theme, hit_map);
        } else {
            self.render_left_panel(frame, body_chunks[0], theme);

            let right_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(75), Constraint::Percentage(25)])
                .split(body_chunks[1]);

            self.render_inspector(frame, right_chunks[0], theme);
            self.render_validation_panel(frame, right_chunks[1], theme);
        }
        self.render_footer(frame, chunks[2], theme);

        // The drill-in editor stays underneath nested modals (picker, text input, confirm, TOML).
        if self.editor_modal.is_some() {
            self.render_editor_modal(frame, area, theme);
        }
        match self.input_mode {
            InputMode::TomlModal => self.render_toml_modal(frame, area, theme),
            InputMode::ConfirmModal => self.render_confirm_modal(frame, area, theme),
            InputMode::SelectingOption => self.render_option_picker_modal(frame, area, theme),
            InputMode::EditingText => self.render_text_input_modal(frame, area, theme),
            InputMode::RunModal => self.render_run_modal(frame, area, theme),
            InputMode::EditorModal | InputMode::Normal => {}
        }
    }

    /// Renders the sub-tab bar and registers one hit rect per label, derived from the rendered text.
    fn render_sub_tabs(&self, frame: &mut Frame, area: Rect, theme: &Theme, hit_map: &mut HitMap) {
        let tabs = [
            (WorkflowSubTab::Workflows, " [1] Workflows "),
            (WorkflowSubTab::Loops, " [2] Loops "),
            (WorkflowSubTab::Blocks, " [3] Blocks "),
        ];
        let mut spans = vec![Span::raw(" ")];
        let mut x = area.x.saturating_add(1);
        for (idx, (tab, label)) in tabs.iter().enumerate() {
            let style = if self.sub_tab == *tab {
                Style::default()
                    .fg(theme.accent_fg)
                    .bg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.muted)
            };
            let width = label.chars().count() as u16;
            hit_map.push(Rect::new(x, area.y, width, 1), HitTarget::SubTab(idx));
            x = x.saturating_add(width).saturating_add(1);
            spans.push(Span::styled(*label, style));
            spans.push(Span::raw(" "));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_left_panel(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(5)])
            .split(area);

        let report = self.active_validation_report();
        let status_badge = if !report.errors.is_empty() {
            Span::styled(
                "✗",
                Style::default()
                    .fg(theme.danger)
                    .add_modifier(Modifier::BOLD),
            )
        } else if !report.warnings.is_empty() {
            Span::styled(
                "▲",
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                "●",
                Style::default()
                    .fg(theme.success)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let file_header = match self.sub_tab {
            WorkflowSubTab::Workflows | WorkflowSubTab::Loops => return,
            WorkflowSubTab::Blocks => Line::from(vec![
                Span::raw(format!(
                    " Roles: {} | Gate Templates: {} ",
                    self.roles.len(),
                    self.gate_templates.len()
                )),
                status_badge,
            ]),
        };

        frame.render_widget(
            Paragraph::new(file_header).block(Block::default().borders(Borders::ALL)),
            chunks[0],
        );

        let border_style = if self.focus == FocusPane::LeftList {
            Style::default().fg(theme.border_focus)
        } else {
            Style::default().fg(theme.border)
        };

        match self.sub_tab {
            WorkflowSubTab::Workflows | WorkflowSubTab::Loops => {}
            WorkflowSubTab::Blocks => {
                let inner = (chunks[1].width as usize).saturating_sub(4);
                let row = |left: String, right: String, right_color| {
                    let used = left.chars().count() + right.chars().count();
                    let pad = inner.saturating_sub(used).max(1);
                    ListItem::new(Line::from(vec![
                        Span::raw(left),
                        Span::raw(" ".repeat(pad)),
                        Span::styled(right, Style::default().fg(right_color)),
                    ]))
                };
                let header = |label: String, color| {
                    ListItem::new(Line::from(Span::styled(
                        label,
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    )))
                };
                let mut items = Vec::new();
                items.push(header(
                    format!("Roles ({})", self.roles.len()),
                    theme.accent,
                ));
                for role in &self.roles {
                    items.push(row(
                        format!("{}.md", role.name),
                        role.origin.label().to_string(),
                        theme.muted,
                    ));
                }
                items.push(header(
                    format!("Gate Templates ({})", self.gate_templates.len()),
                    theme.warning,
                ));
                for tpl in &self.gate_templates {
                    items.push(row(
                        tpl.template.name.clone(),
                        format!("{} chk", tpl.template.checks.len()),
                        theme.muted,
                    ));
                }
                let mut state = ListState::default();
                let total = self.roles.len() + self.gate_templates.len();
                if total > 0 {
                    let sel = self.selected_bloco_idx.min(total - 1);
                    // Rows include the two non-selectable headers.
                    let row_idx = if sel < self.roles.len() {
                        sel + 1
                    } else {
                        sel + 2
                    };
                    state.select(Some(row_idx));
                }
                let list = List::new(items)
                    .block(
                        Block::default()
                            .title(" Blocks: ROLES & GATES ")
                            .borders(Borders::ALL)
                            .border_style(border_style),
                    )
                    .highlight_style(
                        Style::default()
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD),
                    )
                    .highlight_symbol("▶ ");
                frame.render_stateful_widget(list, chunks[1], &mut state);
            }
        }
    }

    fn render_inspector(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let border_style = if self.focus == FocusPane::Inspector {
            Style::default().fg(theme.border_focus)
        } else {
            Style::default().fg(theme.border)
        };
        let block = Block::default()
            .title(" Inspector ")
            .borders(Borders::ALL)
            .border_style(border_style);

        let mut lines: Vec<Line> = Vec::new();
        let field_line =
            |idx: usize, label: &str, value: String, focused: bool, selected: usize| {
                let marker = if focused && idx == selected {
                    "▶ "
                } else {
                    "  "
                };
                let style = if focused && idx == selected {
                    Style::default()
                        .fg(theme.border_focus)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Line::from(Span::styled(format!("{marker}{label}: {value}"), style))
            };
        let focused = self.focus == FocusPane::Inspector;

        match self.sub_tab {
            WorkflowSubTab::Workflows | WorkflowSubTab::Loops => {}
            WorkflowSubTab::Blocks => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::Role(idx)) => {
                        if let Some(role) = self.roles.get(*idx) {
                            let used_in: Vec<&str> = self
                                .loops
                                .iter()
                                .filter(|l| {
                                    l.stages.iter().any(|s| !s.is_gate && s.role == role.name)
                                })
                                .map(|l| l.name.as_str())
                                .collect();
                            lines.push(Line::from(Span::styled(
                                format!("Role Prompt: {}.md", role.name),
                                Style::default()
                                    .fg(theme.accent)
                                    .add_modifier(Modifier::BOLD),
                            )));
                            lines.push(Line::from(Span::styled(
                                "[Edit Role Prompt]",
                                Style::default().fg(theme.info),
                            )));
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "used in: {} · verdict tag: {}",
                                    if used_in.is_empty() {
                                        "(none)".to_string()
                                    } else {
                                        used_in.join(", ")
                                    },
                                    if role.has_verdict_marker {
                                        "present"
                                    } else {
                                        "absent"
                                    }
                                ),
                                Style::default().fg(theme.muted),
                            )));
                            lines.push(Line::from(""));
                            let md = crate::tui::markdown::render_markdown(
                                &role.content,
                                (area.width as usize).saturating_sub(2),
                                theme,
                            );
                            lines.extend(md.into_iter().skip(self.role_preview_scroll as usize));
                        }
                    }
                    Some(BlocoEntry::GateTemplate(idx)) => {
                        if let Some(item) = self.gate_templates.get(*idx) {
                            let t = &item.template;
                            lines.push(Line::from(Span::styled(
                                format!("Gate Template: {}", t.name),
                                Style::default()
                                    .fg(theme.warning)
                                    .add_modifier(Modifier::BOLD),
                            )));
                            lines.push(Line::from(Span::styled(
                                t.description.clone(),
                                Style::default().fg(theme.muted),
                            )));
                            lines.push(Line::from(format!(
                                "gate_mode: {} writes: {}",
                                t.gate_mode.as_str(),
                                t.writes.as_deref().unwrap_or("(none)")
                            )));
                            lines.push(Line::from(""));
                            lines.push(Line::from(Span::styled(
                                "Checks:",
                                Style::default().add_modifier(Modifier::BOLD),
                            )));
                            let inner = (area.width as usize).saturating_sub(6).max(4);
                            for (ci, chk) in t.checks.iter().enumerate() {
                                let sel = focused && self.inspector_field_idx == 7 + ci;
                                let color = if sel {
                                    theme.border_focus
                                } else {
                                    theme.border
                                };
                                let st = Style::default().fg(color);
                                let text = truncate_chars(&format!("$ {chk}"), inner);
                                let pad = inner.saturating_sub(text.chars().count());
                                lines.push(Line::from(Span::styled(
                                    format!("┌{}┐", "─".repeat(inner + 2)),
                                    st,
                                )));
                                lines.push(Line::from(vec![
                                    Span::styled("│ ", st),
                                    Span::raw(text),
                                    Span::styled(format!("{} │", " ".repeat(pad)), st),
                                ]));
                                lines.push(Line::from(Span::styled(
                                    format!("└{}┘", "─".repeat(inner + 2)),
                                    st,
                                )));
                            }
                            if focused {
                                lines.push(Line::from(""));
                                let fields: [(&str, String); 7] = [
                                    ("name", t.name.clone()),
                                    ("description", t.description.clone()),
                                    ("gate_mode", t.gate_mode.as_str().to_string()),
                                    (
                                        "expect_fail",
                                        format!("[{}]", if t.expect_fail { "x" } else { " " }),
                                    ),
                                    (
                                        "timeout_secs",
                                        t.timeout_secs
                                            .map(|v| v.to_string())
                                            .unwrap_or_else(|| "(default)".to_string()),
                                    ),
                                    (
                                        "writes",
                                        t.writes.clone().unwrap_or_else(|| "(none)".to_string()),
                                    ),
                                    ("+ Add check", "[Enter]".to_string()),
                                ];
                                for (i, (label, value)) in fields.into_iter().enumerate() {
                                    lines.push(field_line(
                                        i,
                                        label,
                                        value,
                                        focused,
                                        self.inspector_field_idx,
                                    ));
                                }
                            }
                        }
                    }
                    None => {}
                }
            }
        }

        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
    }

    fn render_validation_panel(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let report = self.active_validation_report();
        let (badge, color) = if !report.errors.is_empty() {
            (
                format!("✗ INVALID ({} err)", report.errors.len()),
                theme.danger,
            )
        } else if !report.warnings.is_empty() {
            (
                format!("▲ VALID ({} warn)", report.warnings.len()),
                theme.warning,
            )
        } else {
            ("✓ VALID".to_string(), theme.success)
        };

        let border_style = if self.focus == FocusPane::ValidationLog {
            Style::default().fg(theme.border_focus)
        } else {
            Style::default().fg(theme.border)
        };

        let mut lines = vec![Line::from(Span::styled(
            badge,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))];
        for err in &report.errors {
            let prefix = err.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("✗ [{prefix}] {}", err.message),
                Style::default().fg(theme.danger),
            )));
        }
        for warn in &report.warnings {
            let prefix = warn.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("▲ [{prefix}] {}", warn.message),
                Style::default().fg(theme.warning),
            )));
        }

        let para = Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Live Validation ")
                    .borders(Borders::ALL)
                    .border_style(border_style),
            )
            .scroll((self.validation_scroll, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(para, area);
    }

    fn render_workflows_list(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let border = if self.focus == FocusPane::LeftList {
            theme.border_focus
        } else {
            theme.border
        };
        let items: Vec<ListItem> = if self.workflows.is_empty() {
            vec![ListItem::new(Span::styled(
                " No workflows yet",
                Style::default().fg(theme.muted),
            ))]
        } else {
            self.workflows
                .iter()
                .map(|w| {
                    let mut spans = vec![Span::styled(
                        w.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    )];
                    if w.dirty {
                        spans.push(Span::raw("*"));
                    }
                    if w.legacy {
                        spans.push(Span::styled(
                            "  legacy loop file",
                            Style::default().fg(theme.warning),
                        ));
                    } else {
                        spans.push(Span::styled(
                            format!("  {} step(s)", w.steps.len()),
                            Style::default().fg(theme.muted),
                        ));
                    }
                    if let Some(st) = &w.run_state {
                        let (icon, _, color) = run_status_display(st, self.pid_alive, theme);
                        spans.push(Span::styled(format!(" {icon}"), Style::default().fg(color)));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect()
        };
        let mut state = ListState::default();
        if !self.workflows.is_empty() {
            state.select(Some(self.active_workflow_idx.min(self.workflows.len() - 1)));
        }
        let list = List::new(items)
            .block(
                Block::default()
                    .title(format!(" Workflows ({}) ", self.workflows.len()))
                    .title_top(
                        Line::from(Span::styled(" + New ", Style::default().fg(theme.accent)))
                            .right_aligned(),
                    )
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border)),
            )
            .highlight_style(
                Style::default()
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_workflow_inspector(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let border = if self.focus == FocusPane::Inspector {
            theme.border_focus
        } else {
            theme.border
        };
        let outer = Block::default()
            .title(" Workflow Inspector ")
            .title_top(
                Line::from(Span::styled(
                    " [View TOML] [Run Workflow] ",
                    Style::default().fg(theme.accent),
                ))
                .right_aligned(),
            )
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border));
        let inner = outer.inner(area);
        frame.render_widget(outer, area);
        let Some(wf) = self.active_workflow() else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    " No Workflow — press [n]",
                    Style::default().fg(theme.muted),
                )),
                inner,
            );
            return;
        };
        let run_h = if wf.run_state.is_some() { 5 } else { 0 };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3.min(inner.height)),
                Constraint::Min(0),
                Constraint::Length(run_h.min(inner.height.saturating_sub(3))),
            ])
            .split(inner);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    format!("{}{}", wf.name, if wf.dirty { "*" } else { "" }),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    wf.description.clone(),
                    Style::default().fg(theme.muted),
                )),
                Line::from(format!("Path: {}", wf.path.display())),
            ]),
            chunks[0],
        );

        // Step cards (4 rows each), scrolled to keep the selection visible.
        const CARD_H: u16 = 4;
        let cards_area = chunks[1];
        let per_page = (cards_area.height / CARD_H) as usize;
        if per_page > 0 {
            let selected = self.selected_step_idx.min(wf.steps.len().saturating_sub(1));
            let first = (selected + 1).saturating_sub(per_page);
            for (row, (i, step)) in wf
                .steps
                .iter()
                .enumerate()
                .skip(first)
                .take(per_page)
                .enumerate()
            {
                let rect = Rect::new(
                    cards_area.x,
                    cards_area.y + row as u16 * CARD_H,
                    cards_area.width,
                    CARD_H,
                );
                let card_border = if i == selected && self.focus == FocusPane::Inspector {
                    theme.border_focus
                } else {
                    theme.border
                };
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(card_border));
                let card_inner = block.inner(rect);
                frame.render_widget(block, rect);
                let width = card_inner.width as usize;
                let loop_missing = !self.loops.iter().any(|l| l.name == step.loop_name);
                let loop_style = if loop_missing {
                    Style::default().fg(theme.danger)
                } else {
                    Style::default()
                };
                let policies = format!(
                    "on_escalate={} · on_error={}",
                    policy_str(step.on_escalate),
                    policy_str(step.on_error)
                );
                let head = format!("{}. {} → loop: ", i + 1, step.id);
                let loop_label = if loop_missing {
                    format!("{} (not found)", step.loop_name)
                } else {
                    step.loop_name.clone()
                };
                let used = head.chars().count() + loop_label.chars().count();
                let pad = width.saturating_sub(used + policies.chars().count()).max(1);
                let line1 = Line::from(vec![
                    Span::styled(head, Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(loop_label, loop_style),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(policies, Style::default().fg(theme.muted)),
                ]);
                let text = match step.input_kind {
                    StepInputKind::Prompt => {
                        format!("prompt: \"{}\"", step.prompt.replace('\n', " "))
                    }
                    StepInputKind::InputFile => format!("input_file: {}", step.input_file),
                };
                let icon = wf
                    .run_state
                    .as_ref()
                    .and_then(|r| r.steps.get(i))
                    .map(|r| step_status_icon(r.status))
                    .unwrap_or("");
                let text = truncate_chars(&text, width.saturating_sub(2));
                let pad2 = width.saturating_sub(text.chars().count() + 1);
                let line2 = Line::from(vec![
                    Span::styled(text, Style::default().fg(theme.muted)),
                    Span::raw(" ".repeat(pad2)),
                    Span::raw(icon),
                ]);
                frame.render_widget(Paragraph::new(vec![line1, line2]), card_inner);
            }
        }

        // Last run.
        if let Some(st) = &wf.run_state {
            let (icon, label, color) = run_status_display(st, self.pid_alive, theme);
            let actions: Vec<Span> = run_actions(st, self.pid_alive)
                .into_iter()
                .flat_map(|a| {
                    [
                        Span::styled(a.label(), Style::default().fg(theme.accent)),
                        Span::raw("  "),
                    ]
                })
                .collect();
            let lines = vec![
                Line::from(vec![
                    Span::raw(format!("{} ", st.pipeline_run_id)),
                    Span::styled(format!("{icon} {label}"), Style::default().fg(color)),
                ]),
                Line::from(format!("branch {}", st.branch)),
                Line::from(actions),
            ];
            frame.render_widget(
                Paragraph::new(lines).block(
                    Block::default()
                        .title(" Last run ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(theme.border)),
                ),
                chunks[2],
            );
        }
    }

    fn render_loops_list(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let border = if self.focus == FocusPane::LeftList {
            theme.border_focus
        } else {
            theme.border
        };
        let items: Vec<ListItem> = self
            .loops
            .iter()
            .map(|lp| {
                let mut spans = vec![Span::styled(
                    lp.name.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                )];
                if lp.dirty {
                    spans.push(Span::raw("*"));
                }
                spans.push(Span::styled(
                    format!("  [{}]", lp.origin.label()),
                    Style::default().fg(theme.muted),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect();
        let mut state = ListState::default();
        if !items.is_empty() {
            state.select(Some(self.active_loop_idx.min(items.len() - 1)));
        }
        let list = List::new(items)
            .block(
                Block::default()
                    .title(format!(" Loops ({}) ", self.loops.len()))
                    .title_top(
                        Line::from(Span::styled(
                            " + New Loop ",
                            Style::default().fg(theme.accent),
                        ))
                        .right_aligned(),
                    )
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border)),
            )
            .highlight_style(
                Style::default()
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_loop_inspector(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        hit_map: &mut HitMap,
    ) {
        let outer = Block::default()
            .title(" Loop Inspector & Validator ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border));
        let inner = outer.inner(area);
        frame.render_widget(outer, area);
        let Some(lp) = self.active_loop() else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    " No Loop — press [n]",
                    Style::default().fg(theme.muted),
                )),
                inner,
            );
            return;
        };

        let diagram = render_loop_flow_diagram(&lp.stages, theme);
        let issue_lines = lp.validation.errors.len() + lp.validation.warnings.len();
        let wanted = (diagram.len() + issue_lines + 2) as u16;
        let val_h = wanted.min(inner.height / 2).max(3.min(inner.height));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2.min(inner.height)),
                Constraint::Length(val_h),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(inner);

        // Header: name + description, max_cycles (display only) on the right.
        let cycles_prefix = "max_cycles: ";
        let cycles_num = format!(" {} ", lp.max_cycles);
        let max_cycles = format!("{cycles_prefix}[-]{cycles_num}[+]");
        let header = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(max_cycles.chars().count() as u16),
            ])
            .split(chunks[0]);
        let header_on = self.focus == FocusPane::Inspector && self.header_selected();
        let cycles_x = header[1].x;
        let dec_x = cycles_x + cycles_prefix.chars().count() as u16;
        let inc_x = dec_x + 3 + cycles_num.chars().count() as u16;
        hit_map.push(
            Rect::new(dec_x, header[1].y, 3, 1),
            HitTarget::Action(ActionId::Loops(LoopAction::MaxCyclesDec)),
        );
        hit_map.push(
            Rect::new(inc_x, header[1].y, 3, 1),
            HitTarget::Action(ActionId::Loops(LoopAction::MaxCyclesInc)),
        );
        hit_map.push(
            header[0],
            HitTarget::Action(ActionId::Loops(LoopAction::OpenSettings)),
        );
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    format!("{}{}", if header_on { "▶ " } else { "" }, lp.name),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    lp.description.clone(),
                    Style::default().fg(theme.muted),
                )),
            ]),
            header[0],
        );
        frame.render_widget(
            Paragraph::new(Span::styled(max_cycles, Style::default().fg(theme.text))),
            header[1],
        );

        // Validation box.
        let reachable = reachable_stage_count(&lp.stages);
        let (title, color) = loop_validation_summary(&lp.validation, reachable, theme);
        let mut lines = diagram;
        for err in &lp.validation.errors {
            let id = err.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("✗ [{id}] {}", err.message),
                Style::default().fg(theme.danger),
            )));
        }
        for warn in &lp.validation.warnings {
            let id = warn.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("▲ [{id}] {}", warn.message),
                Style::default().fg(theme.warning),
            )));
        }
        let limits = format!(
            " timeout={}s · stall={}s ",
            lp.stage_timeout_secs, lp.stall_secs
        );
        frame.render_widget(
            Paragraph::new(lines)
                .block(
                    Block::default()
                        .title(Span::styled(
                            format!(" {title} "),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ))
                        .title_top(
                            Line::from(Span::styled(limits, Style::default().fg(theme.muted)))
                                .right_aligned(),
                        )
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(color)),
                )
                .scroll((self.validation_scroll, 0)),
            chunks[1],
        );

        let buttons = [
            ("[+ LLM Stage]", LoopAction::AddLlmStage),
            ("[+ Gate Stage]", LoopAction::AddGateStage),
            ("[Remove]", LoopAction::RemoveStage),
            ("[TOML]", LoopAction::Toml),
        ];
        let buttons_w: u16 = buttons
            .iter()
            .map(|(l, _)| l.chars().count() as u16 + 1)
            .sum();
        let bar = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(buttons_w)])
            .split(chunks[2]);
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("STAGES ({})", lp.stages.len()),
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            )),
            bar[0],
        );
        let mut spans = Vec::new();
        let mut bx = bar[1].x;
        for (label, action) in buttons {
            let w = label.chars().count() as u16;
            hit_map.push(
                Rect::new(bx, bar[1].y, w, 1),
                HitTarget::Action(ActionId::Loops(action)),
            );
            bx += w + 1;
            spans.push(Span::styled(label, Style::default().fg(theme.accent)));
            spans.push(Span::raw(" "));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), bar[1]);

        // Stage cards (3 rows each), scrolled to keep the selection visible.
        const CARD_H: u16 = 4;
        let cards_area = chunks[3];
        let per_page = (cards_area.height / CARD_H) as usize;
        if per_page == 0 {
            return;
        }
        let selected = self
            .selected_stage_idx
            .min(lp.stages.len().saturating_sub(1));
        let first = (selected + 1).saturating_sub(per_page);
        for (row, (i, st)) in lp
            .stages
            .iter()
            .enumerate()
            .skip(first)
            .take(per_page)
            .enumerate()
        {
            let rect = Rect::new(
                cards_area.x,
                cards_area.y + row as u16 * CARD_H,
                cards_area.width,
                CARD_H,
            );
            let border = if i == selected {
                theme.border_focus
            } else {
                theme.border
            };
            hit_map.push(
                rect,
                HitTarget::Action(ActionId::Loops(LoopAction::SelectStage(i))),
            );
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border));
            let card_inner = block.inner(rect);
            frame.render_widget(block, rect);
            frame.render_widget(
                Paragraph::new(stage_card_lines(st, card_inner.width as usize, theme)),
                card_inner,
            );
        }
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let keys = keys::hint_line(&self.keybindings().tab_sections);
        let text = match &self.status_message {
            Some(msg) => format!("{msg}  |  {keys}"),
            None => keys,
        };
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(theme.muted))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(theme.border)),
                ),
            area,
        );
    }

    fn render_editor_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(modal) = self.editor_modal else {
            return;
        };
        if modal == EditorModal::Step {
            let Some(step) = self
                .active_workflow()
                .and_then(|w| w.steps.get(self.selected_step_idx))
            else {
                return;
            };
            self.render_modal_rows(
                frame,
                area,
                theme,
                format!(" Edit step: {} ", step.id),
                step_field_rows(step),
            );
            return;
        }
        let Some(lp) = self.active_loop() else {
            return;
        };
        let (title, rows): (String, Vec<(String, String)>) = match modal {
            EditorModal::Step => return,
            EditorModal::LoopSettings => (
                " Loop settings ".to_string(),
                vec![
                    ("name".to_string(), lp.name.clone()),
                    ("description".to_string(), lp.description.clone()),
                    (
                        "stage_timeout_secs".to_string(),
                        lp.stage_timeout_secs.to_string(),
                    ),
                    ("stall_secs".to_string(), lp.stall_secs.to_string()),
                    (
                        "tool_stall_secs".to_string(),
                        lp.tool_stall_secs.to_string(),
                    ),
                    (
                        "max_duration_secs".to_string(),
                        lp.max_duration_secs.to_string(),
                    ),
                ],
            ),
            EditorModal::Stage => {
                let Some(st) = lp.stages.get(self.selected_stage_idx) else {
                    return;
                };
                (format!(" Edit stage: {} ", st.id), stage_field_rows(st))
            }
        };
        self.render_modal_rows(frame, area, theme, title, rows);
    }

    fn render_modal_rows(
        &self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        title: String,
        rows: Vec<(String, String)>,
    ) {
        let popup = centered_rect(70, 70, area);
        frame.render_widget(Clear, popup);
        let items: Vec<ListItem> = rows
            .iter()
            .map(|(label, value)| ListItem::new(format!("{label}: {value}")))
            .collect();
        let mut state = ListState::default();
        if !items.is_empty() {
            state.select(Some(self.modal_cursor.min(items.len() - 1)));
        }
        let list = List::new(items)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.border_focus)),
            )
            .highlight_style(
                Style::default()
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, popup, &mut state);
    }

    fn render_toml_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let popup = centered_rect(80, 80, area);
        frame.render_widget(Clear, popup);
        let para = Paragraph::new(self.toml_modal_content.as_str())
            .block(
                Block::default()
                    .title(self.toml_modal_title.as_str())
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.border_focus)),
            )
            .scroll((self.toml_modal_scroll, 0));
        frame.render_widget(para, popup);
    }

    fn render_confirm_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some((msg, _)) = &self.confirm_prompt else {
            return;
        };
        let popup = centered_rect(60, 22, area);
        frame.render_widget(Clear, popup);
        let para = Paragraph::new(msg.as_str())
            .block(
                Block::default()
                    .title(" Confirm ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.warning)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(para, popup);
    }

    fn render_option_picker_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(picker) = &self.option_picker else {
            return;
        };
        let popup = centered_rect(55, 50, area);
        frame.render_widget(Clear, popup);
        let items: Vec<ListItem> = picker
            .options
            .iter()
            .map(|o| ListItem::new(o.as_str()))
            .collect();
        let mut state = ListState::default();
        if !items.is_empty() {
            state.select(Some(picker.selected.min(items.len() - 1)));
        }
        let list = List::new(items)
            .block(
                Block::default()
                    .title(format!(" {} ", picker.title))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.border_focus)),
            )
            .highlight_style(
                Style::default()
                    .bg(theme.selection_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, popup, &mut state);
    }

    fn render_text_input_modal(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let popup = centered_rect(65, 25, area);
        frame.render_widget(Clear, popup);
        let text = format!("{}\n\n> {}_", self.text_input_label, self.text_input_buf);
        let para = Paragraph::new(text)
            .block(
                Block::default()
                    .title(" Text Input ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(theme.border_focus)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(para, popup);
    }
}

/// Parses `$VISUAL` -> `$EDITOR` -> `vi` into `(bin, args)` without invoking `/bin/sh -c`.
pub fn parse_editor_command(
    visual: Option<&str>,
    editor: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let raw = visual
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| editor.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("vi");

    if raw.contains('\0') {
        bail!("editor command contains null byte");
    }

    let parts = split_shell_words(raw)?;
    let (bin, args) = parts.split_first().context("empty editor command")?;
    Ok((bin.clone(), args.to_vec()))
}

fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        match ch {
            '\\' if !in_single => {
                escaped = true;
                has_token = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if escaped || in_single || in_double {
        bail!("unclosed quote or escape in editor command");
    }
    if has_token {
        words.push(current);
    }
    Ok(words)
}

/// Trait for terminal suspension/restoration so RAII guard behavior can be unit-tested without a TTY.
pub trait EditorTerminalOps {
    fn suspend(&mut self) -> Result<()>;
    fn restore(&mut self) -> Result<()>;
}

pub struct CrosstermEditorOps<'a, B: Backend> {
    pub terminal: &'a mut Terminal<B>,
}

impl<B: Backend> EditorTerminalOps for CrosstermEditorOps<'_, B> {
    fn suspend(&mut self) -> Result<()> {
        disable_raw_mode().context("disable_raw_mode failed")?;
        let mut stdout = io::stdout();
        execute!(stdout, LeaveAlternateScreen).context("LeaveAlternateScreen failed")?;
        self.terminal.show_cursor().context("show_cursor failed")?;
        Ok(())
    }

    fn restore(&mut self) -> Result<()> {
        let _ = enable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, EnterAlternateScreen);
        let _ = self.terminal.hide_cursor();
        let _ = self.terminal.clear();
        Ok(())
    }
}

pub struct EditorSuspendGuard<'a, O: EditorTerminalOps> {
    ops: &'a mut O,
}

impl<'a, O: EditorTerminalOps> EditorSuspendGuard<'a, O> {
    pub fn new(ops: &'a mut O) -> Result<Self> {
        ops.suspend()?;
        Ok(Self { ops })
    }
}

impl<O: EditorTerminalOps> Drop for EditorSuspendGuard<'_, O> {
    fn drop(&mut self) {
        let _ = self.ops.restore();
    }
}

/// Suspends the terminal with a RAII Drop guard, spawns `$VISUAL`/`$EDITOR`/`vi` on `file_path`,
/// and guarantees terminal restoration even on error.
pub fn run_editor_with_ops<O: EditorTerminalOps, F>(
    ops: &mut O,
    file_path: &Path,
    visual: Option<&str>,
    editor: Option<&str>,
    runner: F,
) -> Result<()>
where
    F: FnOnce(&str, &[String], &Path) -> Result<()>,
{
    let (bin, args) = parse_editor_command(visual, editor)?;
    let _guard = EditorSuspendGuard::new(ops)?;
    runner(&bin, &args, file_path)
}

pub fn launch_external_editor<B: Backend>(
    terminal: &mut Terminal<B>,
    file_path: &Path,
) -> Result<()> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let mut ops = CrosstermEditorOps { terminal };
    run_editor_with_ops(
        &mut ops,
        file_path,
        visual.as_deref(),
        editor.as_deref(),
        |bin, args, path| {
            let status = Command::new(bin)
                .args(args)
                .arg(path)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .with_context(|| format!("failed to launch editor '{bin}'"))?;
            if !status.success() {
                bail!("editor '{bin}' exited with status {status}");
            }
            Ok(())
        },
    )
}

pub fn build_role_scaffold(
    name: &str,
    provider: Provider,
    model: Option<&str>,
    verdict_gate: bool,
) -> String {
    let model_note = match model {
        Some(m) if !m.trim().is_empty() => format!("{}:{m}", provider.as_str()),
        _ => provider.as_str().to_string(),
    };
    if verdict_gate {
        format!(
            "# Role: {name}\n\
             <!-- base: {model_note} | verdict_gate: true -->\n\n\
             ## Responsibility\n\
             Critically review the work done by cross-referencing `input.md` against the **exact commands and output summaries** actually executed by the deterministic Gate, identifying requirements or edge cases lacking test coverage.\n\n\
             ## Verification Rules\n\
             - Rely exclusively on deterministic Gate evidence (actual commands and outputs), never on textual claims from the `worker`.\n\
             - Do not limit inspection to `current.diff`: verify that every requirement in `input.md` has a corresponding deterministic check.\n\n\
             ## Output\n\
             End your response with exactly one line:\n\
             - `VERDICT: PASS`\n\
             - `VERDICT: RETRY`\n"
        )
    } else {
        format!(
            "# Role: {name}\n\
             <!-- base: {model_note} | verdict_gate: false -->\n\n\
             ## Responsibility\n\
             Execute the task described in `input.md` while respecting project constraints.\n"
        )
    }
}

fn build_loop_draft(
    raw: &str,
    origin: ItemOrigin,
    path: Option<PathBuf>,
    roles: &BTreeMap<String, String>,
) -> Option<LoopFileDraft> {
    let validation = validate_loop_for_tui(raw, roles, false);
    match parse_workflow_unresolved(raw) {
        Ok(wf) => Some(LoopFileDraft::from_unresolved(
            &wf,
            origin,
            path,
            raw.to_string(),
            validation,
        )),
        Err(_) => {
            let fallback_name = path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("invalid-loop")
                .to_string();
            Some(LoopFileDraft {
                name: fallback_name,
                description: String::new(),
                max_cycles: 3,
                stage_timeout_secs: 1800,
                stall_secs: 600,
                tool_stall_secs: 1200,
                max_duration_secs: 7200,
                stages: Vec::new(),
                origin,
                path,
                dirty: false,
                raw_toml: raw.to_string(),
                validation,
            })
        }
    }
}

/// Message shown when the old `.loops` layout is detected.
pub const OLD_LAYOUT_MESSAGE: &str =
    "old .loops layout detected; see docs/migrations/2026-12-loops-layout.md";

/// True when `raw` only parses as a loop: has `[[stages]]` and no `[[steps]]`.
pub fn is_legacy_loop_toml(raw: &str) -> bool {
    let has = |tag: &str| raw.lines().any(|l| l.trim() == tag);
    has("[[stages]]") && !has("[[steps]]")
}

/// Detects the pre-migration layout under `<repo>/.loops/`.
pub fn old_layout_detected(repo_root: &Path) -> bool {
    let loops = repo_root.join(".loops");
    if loops.join("pipelines").exists() || loops.join("pipeline-runs").exists() {
        return true;
    }
    read_dir_ext(&loops.join("workflows"), "toml")
        .iter()
        .any(|(_, _, raw)| is_legacy_loop_toml(raw))
}

fn read_dir_ext(dir: &Path, ext: &str) -> Vec<(String, PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(ext) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(content) = fs::read_to_string(&path) {
            out.push((stem.to_string(), path, content));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn load_latest_runs_by_workflow(runs_dir: &Path) -> BTreeMap<String, WorkflowRunState> {
    let mut map: BTreeMap<String, WorkflowRunState> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Ok(state) = load_pipeline_state(&path) {
            let replace = map
                .get(&state.workflow_name)
                .map(|prev| state.started_at_ms >= prev.started_at_ms)
                .unwrap_or(true);
            if replace {
                map.insert(state.workflow_name.clone(), state);
            }
        }
    }
    map
}

fn ensure_dir_no_symlink(root: &Path, segments: &[&str]) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for seg in segments {
        cur = cur.join(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("refused to traverse symlink at {}", cur.display());
                }
                if !meta.is_dir() {
                    bail!("{} exists and is not a directory", cur.display());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)
                    .with_context(|| format!("failed to create {}", cur.display()))?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(cur)
}

fn atomic_write_no_symlink(path: &Path, content: &str, mode: u32) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refused to overwrite symlink {}", path.display());
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)
            .with_context(|| format!("failed to open {}", tmp.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn format_role_default(rd: &crate::loops::workflow::RoleDefault) -> String {
    match &rd.model {
        Some(m) => format!("{}:{m}", rd.provider.as_str()),
        None => rd.provider.as_str().to_string(),
    }
}

fn policy_str(p: FailurePolicy) -> &'static str {
    match p {
        FailurePolicy::Pause => "pause",
        FailurePolicy::Continue => "continue",
        FailurePolicy::Abort => "abort",
    }
}

fn toml_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else if max_chars > 1 {
        let mut out: String = chars[..max_chars - 1].iter().collect();
        out.push('…');
        out
    } else {
        "…".to_string()
    }
}

fn non_empty(t: &Option<String>) -> Option<&str> {
    t.as_deref().filter(|s| !s.is_empty())
}

/// Number of stages reachable from the first stage through any transition.
pub fn reachable_stage_count(stages: &[StageDraft]) -> usize {
    let mut seen = vec![false; stages.len()];
    let mut stack = Vec::new();
    if !stages.is_empty() {
        seen[0] = true;
        stack.push(0usize);
    }
    while let Some(i) = stack.pop() {
        let st = &stages[i];
        for t in [&st.next, &st.on_pass, &st.on_retry, &st.on_fail]
            .into_iter()
            .filter_map(non_empty)
        {
            if let Some(j) = stages.iter().position(|s| s.id == t) {
                if !seen[j] {
                    seen[j] = true;
                    stack.push(j);
                }
            }
        }
    }
    seen.into_iter().filter(|b| *b).count()
}

/// Title and border color of the validation box for a loop.
pub fn loop_validation_summary(
    report: &LoopValidationReport,
    reachable: usize,
    theme: &Theme,
) -> (String, ratatui::style::Color) {
    if !report.errors.is_empty() {
        (
            format!("✗ Invalid loop ({} errors)", report.errors.len()),
            theme.danger,
        )
    } else if !report.warnings.is_empty() {
        (
            format!("▲ Valid loop ({} warnings)", report.warnings.len()),
            theme.warning,
        )
    } else {
        (
            format!("✓ Valid loop ({reachable} reachable stages)"),
            theme.success,
        )
    }
}

/// `(label, value)` rows of the stage editor, in the order `activate_loop_field` handles them
/// (index `i` here is field `LOOP_GLOBAL_FIELDS + i`).
fn stage_field_rows(st: &StageDraft) -> Vec<(String, String)> {
    let opt = |v: &Option<String>| v.clone().unwrap_or_else(|| "(none)".to_string());
    let flag = |b: bool| if b { "yes" } else { "no" }.to_string();
    let row = |l: &str, v: String| (l.to_string(), v);
    if st.is_gate {
        let mut rows = vec![
            row("id", st.id.clone()),
            row(
                "gate_mode",
                if st.gate_mode == GateMode::FailFast {
                    "fail_fast"
                } else {
                    "collect_all"
                }
                .to_string(),
            ),
            row("expect_fail", flag(st.expect_fail)),
            row(
                "timeout_secs",
                st.timeout_secs
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "(default)".to_string()),
            ),
            row("writes", opt(&st.writes)),
            row("edits", flag(st.edits)),
            row("on_pass", opt(&st.on_pass)),
            row("on_fail", opt(&st.on_fail)),
            row("+ add check", String::new()),
            row("- remove last check", String::new()),
        ];
        rows.extend(
            st.checks
                .iter()
                .enumerate()
                .map(|(i, c)| (format!("check[{}]", i + 1), c.clone())),
        );
        rows
    } else {
        let mut rows = vec![
            row("id", st.id.clone()),
            row("role", st.role.clone()),
            row(
                "provider",
                st.provider
                    .map(|p| format!("{p:?}").to_lowercase())
                    .unwrap_or_else(|| "(inherit default)".to_string()),
            ),
            row("model", opt(&st.model)),
            row("+ add read", String::new()),
            row("- remove read", st.reads.join(", ")),
            row("writes", opt(&st.writes)),
            row("edits", flag(st.edits)),
            row("verdict_gate", flag(st.verdict_gate)),
        ];
        if st.verdict_gate {
            rows.push(row("on_pass", opt(&st.on_pass)));
            rows.push(row("on_retry", opt(&st.on_retry)));
        } else {
            rows.push(row("next", opt(&st.next)));
        }
        rows
    }
}

fn stage_card_lines(st: &StageDraft, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let id_color = if st.is_gate {
        theme.warning
    } else {
        theme.accent
    };
    let mut l1 = vec![Span::styled(
        format!("[{}]", st.id),
        Style::default().fg(id_color).add_modifier(Modifier::BOLD),
    )];
    if st.is_gate {
        l1.push(Span::styled(
            "  COMMAND GATE",
            Style::default().fg(theme.warning),
        ));
        if st.expect_fail {
            l1.push(Span::styled(
                "  [expect_fail]",
                Style::default().fg(theme.muted),
            ));
        }
    } else {
        l1.push(Span::styled(
            format!("  ROLE: {}", st.role),
            Style::default().fg(theme.accent),
        ));
        let provider = st.provider.map(|p| p.as_str()).unwrap_or("default");
        let model = st.model.as_deref().unwrap_or("default");
        l1.push(Span::styled(
            format!("  {provider}:{model}"),
            Style::default().fg(theme.info),
        ));
    }
    if st.edits {
        l1.push(Span::styled(
            "  edits=true",
            Style::default().fg(theme.success),
        ));
    }
    if st.verdict_gate {
        l1.push(Span::styled(
            "  verdict_gate",
            Style::default().fg(theme.warning),
        ));
    }
    let detail = if st.is_gate {
        let cmds = if st.checks.is_empty() {
            st.command.clone().unwrap_or_default()
        } else {
            st.checks.join(" ; ")
        };
        format!("cmd: {cmds}")
    } else {
        let writes = st.writes.as_deref().unwrap_or("-");
        format!("reads: [{}] · writes: {writes}", st.reads.join(", "))
    };
    vec![
        Line::from(l1),
        Line::from(Span::styled(
            truncate_chars(&detail, width),
            Style::default().fg(theme.muted),
        )),
    ]
}

pub fn render_loop_flow_diagram(stages: &[StageDraft], theme: &Theme) -> Vec<Line<'static>> {
    let Some(first) = stages.first() else {
        return vec![Line::from(Span::styled(
            "  (no stage defined)",
            Style::default().fg(theme.muted),
        ))];
    };
    let bold = |c| Style::default().fg(c).add_modifier(Modifier::BOLD);
    let mut out = vec![Line::from(vec![
        Span::styled("START", bold(theme.success)),
        Span::styled(" ──▶ ", Style::default().fg(theme.success)),
        Span::styled(format!("[{}]", first.id), bold(theme.accent)),
    ])];
    for st in stages {
        let (id_color, kind) = if st.is_gate {
            (theme.warning, "GATE".to_string())
        } else {
            (theme.accent, st.role.clone())
        };
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(format!("[{}]", st.id), bold(id_color)),
            Span::styled(format!(" ({kind})  "), Style::default().fg(theme.muted)),
        ];
        let transitions: [(&str, &str, &Option<String>, ratatui::style::Color); 4] = [
            ("next", "──▶", &st.next, theme.success),
            ("PASS", "──▶", &st.on_pass, theme.success),
            ("RETRY", "↺", &st.on_retry, theme.warning),
            ("FAIL", "↺", &st.on_fail, theme.danger),
        ];
        let mut first_t = true;
        for (label, arrow, target, color) in transitions {
            let Some(target) = non_empty(target) else {
                continue;
            };
            if !first_t {
                spans.push(Span::styled("  │  ", Style::default().fg(theme.muted)));
            }
            first_t = false;
            spans.push(Span::styled(format!("{label} {arrow} "), bold(color)));
            spans.push(Span::styled(
                target.to_string(),
                Style::default().fg(theme.text),
            ));
        }
        out.push(Line::from(spans));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::pipeline::{
        save_pipeline_state, StepRunRecord, PIPELINE_STATE_SCHEMA_VERSION,
    };
    use ratatui::backend::TestBackend;
    use tempfile::TempDir;

    fn buffer_to_text(backend: &TestBackend) -> String {
        let buf = backend.buffer();
        let mut lines = Vec::with_capacity(buf.area.height as usize);
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            lines.push(row);
        }
        lines.join("\n")
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn render_state(state: &WorkflowTuiState) -> String {
        let backend = TestBackend::new(160, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| state.render(f, f.area(), &Theme::default(), &mut HitMap::default()))
            .unwrap();
        buffer_to_text(terminal.backend())
    }

    #[test]
    fn subtab_navigation_and_rendering_across_both_subtabs() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        assert_eq!(state.sub_tab, WorkflowSubTab::Loops);

        let text1 = render_state(&state);
        assert!(text1.contains("[1] Workflows"));
        assert!(text1.contains("[2] Loops"));
        assert!(text1.contains("[3] Blocks"));
        assert!(!text1.contains("Pipelines"));
        assert!(text1.contains("Loops ("));
        assert!(text1.contains("+ New Loop"));
        assert!(text1.contains("Loop Inspector & Validator"));
        assert!(text1.contains("STAGES ("));
        assert!(!text1.contains("Live Validation"));

        state.handle_key(key(KeyCode::Char('3'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Blocks);
        let text2 = render_state(&state);
        assert!(text2.contains("Roles ("));
        assert!(text2.contains("Role Prompt: "));
        assert!(!text2.contains("Pipelines"));

        state.handle_key(key(KeyCode::Char('1'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Workflows);
        let text0 = render_state(&state);
        assert!(text0.contains("No workflows yet"));

        let quit = state.handle_key(key(KeyCode::Char('2'))).unwrap();
        assert!(!quit);
        assert_eq!(state.sub_tab, WorkflowSubTab::Loops);
    }

    fn with_gate_template(state: &mut WorkflowTuiState, checks: &[&str]) {
        state.gate_templates.push(GateTemplateItem {
            template: GateTemplate {
                name: "rust-cargo".to_string(),
                description: "cargo checks".to_string(),
                gate_mode: GateMode::FailFast,
                expect_fail: false,
                checks: checks.iter().map(|c| c.to_string()).collect(),
                timeout_secs: None,
                writes: None,
            },
            origin: ItemOrigin::Repo,
            path: PathBuf::from("rust-cargo.toml"),
            dirty: false,
        });
    }

    #[test]
    fn blocks_list_groups_with_headers_and_counts() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.sub_tab = WorkflowSubTab::Blocks;
        with_gate_template(&mut state, &["cargo a"]);
        let text = render_state(&state);
        assert!(text.contains(&format!("Roles ({})", state.roles.len())));
        assert!(text.contains(&format!("Gate Templates ({})", state.gate_templates.len())));
        assert!(text.contains("planner.md"));
        assert_eq!(
            state.bloco_entries().len(),
            state.roles.len() + state.gate_templates.len()
        );
        assert!(text.contains(" chk"));
    }

    #[test]
    fn blocks_role_markdown_rendered_and_gate_checks_in_boxes() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.sub_tab = WorkflowSubTab::Blocks;
        state.roles[0].content = "# Titulo Unico\n\ntexto".to_string();
        state.selected_bloco_idx = 0;
        let text = render_state(&state);
        assert!(text.contains("Role Prompt: "));
        assert!(text.contains("[Edit Role Prompt]"));
        assert!(text.contains("Titulo Unico"));
        assert!(!text.contains("# Titulo Unico"));

        let g = state.roles.len();
        with_gate_template(&mut state, &["cargo a", "cargo b"]);
        state.selected_bloco_idx = g;
        let text = render_state(&state);
        assert!(text.contains("Gate Template: "));
        assert!(text.contains("Checks:"));
        assert!(text.contains("$ cargo a") && text.contains("$ cargo b"));
        assert!(text.matches('┌').count() >= 2);
    }

    #[test]
    fn workflow_files_load_and_loops_tab_keys_never_touch_them() {
        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("workflows");
        fs::create_dir_all(&pipelines_dir).unwrap();
        fs::write(
            pipelines_dir.join("legacy.toml"),
            "name = \"legacy\"\n\n[[steps]]\nid = \"a\"\nloop = \"fast-worker-reviewer\"\nprompt = \"x\"\n",
        )
        .unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        assert!(state.workflows.iter().any(|w| w.name == "legacy"));
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        for ch in ['J', 'K', 'a', 'd', 'R', 'r', 'S', 'X'] {
            state.handle_key(key(KeyCode::Char(ch))).unwrap();
            if state.input_mode != InputMode::Normal {
                state.handle_key(key(KeyCode::Esc)).unwrap();
            }
        }
        assert!(state
            .workflows
            .iter()
            .all(|w| !w.dirty && w.steps.len() == 1));
    }

    #[test]
    fn reorder_steps_and_stages_with_j_and_k_preserves_focus() {
        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("workflows");
        fs::create_dir_all(&pipelines_dir).unwrap();
        fs::write(
            pipelines_dir.join("demo.toml"),
            r#"
name = "demo"
[[steps]]
id = "step-a"
loop = "fast-worker-reviewer"
prompt = "First"

[[steps]]
id = "step-b"
loop = "fast-worker-reviewer"
prompt = "Second"
"#,
        )
        .unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);

        // Stage reordering in the Loops sub-tab
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        let first_id = state.active_loop().unwrap().stages[0].id.clone();
        let second_id = state.active_loop().unwrap().stages[1].id.clone();
        // J/K only reorder stages once the cards have focus (Tab).
        state.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(state.focus, FocusPane::Inspector);
        state.handle_key(key(KeyCode::Char('J'))).unwrap();
        assert_eq!(state.selected_stage_idx, 1);
        assert_eq!(state.active_loop().unwrap().stages[0].id, second_id);
        assert_eq!(state.active_loop().unwrap().stages[1].id, first_id);
    }

    #[test]
    fn live_validation_blocks_run_on_error_and_warns_without_blocking_on_reviewer_isolation() {
        let tmp = TempDir::new().unwrap();
        let wf_dir = tmp.path().join(".loops").join("loops");
        fs::create_dir_all(&wf_dir).unwrap();

        // Loop with blocking error (unknown role)
        fs::write(
            wf_dir.join("broken-loop.toml"),
            r#"
name = "broken-loop"
max_cycles = 2
stage_timeout_secs = 600
stall_secs = 120
tool_stall_secs = 240
max_duration_secs = 1800

[[stages]]
id = "impl"
role = "nonexistent-role"
reads = ["input.md"]
edits = true
verdict_gate = false
next = "done"
"#,
        )
        .unwrap();

        // Loop with reviewer_context_isolation warning (no errors)
        fs::write(
            wf_dir.join("warn-loop.toml"),
            r#"
name = "warn-loop"
max_cycles = 2
stage_timeout_secs = 600
stall_secs = 120
tool_stall_secs = 240
max_duration_secs = 1800

[[stages]]
id = "impl"
role = "worker"
reads = ["input.md"]
writes = "notes.md"
edits = true
verdict_gate = false
next = "rev"

[[stages]]
id = "rev"
role = "reviewer"
reads = ["input.md", "notes.md"]
writes = "review.md"
edits = false
verdict_gate = true
on_pass = "done"
on_retry = "impl"
"#,
        )
        .unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.handle_key(key(KeyCode::Char('2'))).unwrap();

        // Select broken-loop
        let broken_idx = state
            .loops
            .iter()
            .position(|l| l.name == "broken-loop")
            .unwrap();
        state.active_loop_idx = broken_idx;
        let rendered_err = render_state(&state);
        assert!(
            rendered_err.contains("✗ Invalid loop ("),
            "got:\n{rendered_err}"
        );

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert!(
            state
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Execution blocked"),
            "status={:?}",
            state.status_message
        );

        // Select warn-loop
        let warn_idx = state
            .loops
            .iter()
            .position(|l| l.name == "warn-loop")
            .unwrap();
        state.active_loop_idx = warn_idx;
        let rendered_warn = render_state(&state);
        assert!(
            rendered_warn.contains("▲ Valid loop ("),
            "got:\n{rendered_warn}"
        );
        assert!(rendered_warn.contains("notes.md"), "got:\n{rendered_warn}");

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert!(
            !state
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Execution blocked"),
            "status={:?}",
            state.status_message
        );
    }

    #[test]
    fn expect_fail_toggle_updates_stage_badge_and_toml_serialization() {
        let tmp = TempDir::new().unwrap();
        let wf_dir = tmp.path().join(".loops").join("loops");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(
            wf_dir.join("gate-loop.toml"),
            r#"
name = "gate-loop"
max_cycles = 2
stage_timeout_secs = 600
stall_secs = 120
tool_stall_secs = 240
max_duration_secs = 1800

[[stages]]
id = "repro"
checks = ["cargo test repro"]
gate_mode = "fail_fast"
on_pass = "done"
on_fail = "repro"
"#,
        )
        .unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        state.active_loop_idx = state
            .loops
            .iter()
            .position(|l| l.name == "gate-loop")
            .unwrap();

        assert!(!state.active_loop().unwrap().stages[0].expect_fail);
        assert!(!state
            .active_loop()
            .unwrap()
            .to_toml()
            .contains("expect_fail = true"));

        // Open the stage editor and toggle expect_fail (row 2).
        state.focus = FocusPane::Inspector;
        state.inspector_field_idx = LOOP_GLOBAL_FIELDS;
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.modal_cursor = 2;
        state.handle_key(key(KeyCode::Char(' '))).unwrap();
        assert_eq!(state.input_mode, InputMode::EditorModal);
        state.handle_key(key(KeyCode::Esc)).unwrap();

        assert!(state.active_loop().unwrap().stages[0].expect_fail);
        assert!(state
            .active_loop()
            .unwrap()
            .to_toml()
            .contains("expect_fail = true"));

        let rendered = render_state(&state);
        assert!(rendered.contains("[expect_fail]"), "got:\n{rendered}");
    }

    #[test]
    fn editing_text_suppresses_global_shortcuts_q_and_numbers() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Loops);

        // Start editing the description from the loop settings modal (row 1)
        state.focus = FocusPane::Inspector;
        state.inspector_field_idx = 0;
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.modal_cursor = 1;
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditingText);

        // Type 'q', '1', '2', '3' — must NOT quit or switch subtabs!
        for ch in ['q', '1', '2', '3'] {
            let should_quit = state.handle_key(key(KeyCode::Char(ch))).unwrap();
            assert!(!should_quit);
            assert_eq!(state.sub_tab, WorkflowSubTab::Loops);
        }
        assert!(state.text_input_buf.ends_with("q123"));

        state.handle_key(key(KeyCode::Enter)).unwrap();
        // Back to the settings modal, then closed.
        assert_eq!(state.input_mode, InputMode::EditorModal);
        state.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);
    }

    fn run_state_for(status: WorkflowRunStatus, pid: Option<u32>) -> WorkflowRunState {
        WorkflowRunState {
            schema_version: PIPELINE_STATE_SCHEMA_VERSION,
            pipeline_run_id: "run-1".to_string(),
            workflow_name: "pipe".to_string(),
            status,
            branch: "workflow/pipe-run-1".to_string(),
            base_commit: "abc".to_string(),
            current_head_commit: "abc".to_string(),
            current_step_index: 0,
            started_at_ms: 1000,
            finished_at_ms: None,
            active_loop_run_id: None,
            runner_pid: pid,
            steps: vec![
                StepRunRecord {
                    step_index: 0,
                    step_id: "s1".to_string(),
                    loop_name: "sample".to_string(),
                    loop_run_id: None,
                    status: StepOutcomeStatus::Error,
                    committed_sha: None,
                    prompt_override: None,
                    reason: Some("failed".to_string()),
                },
                StepRunRecord {
                    step_index: 1,
                    step_id: "s2".to_string(),
                    loop_name: "sample".to_string(),
                    loop_run_id: None,
                    status: StepOutcomeStatus::Pending,
                    committed_sha: None,
                    prompt_override: None,
                    reason: None,
                },
            ],
        }
    }

    const SAMPLE_WORKFLOW: &str = r#"
name = "pipe"
description = "demo"
[[steps]]
id = "s1"
loop = "sample"
prompt = "Step 1"

[[steps]]
id = "s2"
loop = "ghost"
input_file = "in.md"
"#;

    /// Workflows tab with `pipe` (2 steps; s2 points to a missing loop) and a stored run.
    fn workflow_state_with_run(
        tmp: &TempDir,
        run: Option<WorkflowRunState>,
        wf_toml: &str,
    ) -> WorkflowTuiState {
        let wf_dir = tmp.path().join(".loops").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(wf_dir.join("pipe.toml"), wf_toml).unwrap();
        let loops_dir = tmp.path().join(".loops").join("loops");
        fs::create_dir_all(&loops_dir).unwrap();
        fs::write(loops_dir.join("sample.toml"), SAMPLE_LOOP).unwrap();
        if let Some(run) = run {
            let run_dir = tmp
                .path()
                .join(".loops")
                .join("workflow-runs")
                .join("run-1");
            fs::create_dir_all(&run_dir).unwrap();
            save_pipeline_state(&run_dir, &run).unwrap();
        }
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.sub_tab = WorkflowSubTab::Workflows;
        state
    }

    #[test]
    fn workflows_list_inspector_and_actions_follow_run_state() {
        let cases = [
            (
                WorkflowRunStatus::Running,
                Some(1),
                true,
                "[x] Stop",
                &["[r] Resume", "[A] Abort"][..],
            ),
            (
                WorkflowRunStatus::Paused,
                None,
                true,
                "[r] Resume",
                &["[x] Stop"][..],
            ),
            (
                WorkflowRunStatus::Completed,
                None,
                true,
                "[o] Logs",
                &["[x] Stop", "[r] Resume", "[A] Abort"][..],
            ),
            (
                WorkflowRunStatus::Running,
                Some(1),
                false,
                "interrupted",
                &["[x] Stop", "[r] Resume"][..],
            ),
        ];
        for (status, pid, alive, expected, absent) in cases {
            let tmp = TempDir::new().unwrap();
            let mut state =
                workflow_state_with_run(&tmp, Some(run_state_for(status, pid)), SAMPLE_WORKFLOW);
            state.pid_alive = if alive { |_| true } else { |_| false };
            let text = render_state(&state);
            assert!(text.contains("Workflows (1)"), "{text}");
            assert!(text.contains("+ New"));
            assert!(text.contains("2 step(s)"));
            assert!(text.contains("Workflow Inspector"));
            assert!(text.contains("[View TOML]") && text.contains("[Run Workflow]"));
            assert!(text.contains("1. s1 → loop: sample"));
            assert!(text.contains("on_escalate=pause · on_error=pause"));
            assert!(text.contains("prompt: \"Step 1\""));
            assert!(text.contains("input_file: in.md"));
            assert!(text.contains("ghost (not found)"));
            assert!(text.contains("workflow/pipe-run-1"));
            assert!(
                text.contains(expected),
                "{status:?}: missing {expected}\n{text}"
            );
            for a in absent {
                assert!(!text.contains(a), "{status:?}: unexpected {a}");
            }
        }
    }

    #[test]
    fn paused_run_controls_go_through_the_cli() {
        let tmp = TempDir::new().unwrap();
        let mut state = workflow_state_with_run(
            &tmp,
            Some(run_state_for(WorkflowRunStatus::Paused, None)),
            SAMPLE_WORKFLOW,
        );
        let fake = Arc::new(FakeSpawner::default());
        state.spawner = fake.clone();

        state.handle_key(key(KeyCode::Char('r'))).unwrap();
        assert_eq!(state.input_mode, InputMode::EditingText);
        type_text(&mut state, "go");
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.handle_key(key(KeyCode::Char('S'))).unwrap();
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        state.handle_key(key(KeyCode::Char('y'))).unwrap();
        state.handle_key(key(KeyCode::Char('A'))).unwrap();
        state.handle_key(key(KeyCode::Char('y'))).unwrap();
        // Stop is not offered for a paused run.
        state.handle_key(key(KeyCode::Char('x'))).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);

        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                vec!["workflow", "resume", "run-1", "--prompt", "go"],
                vec!["workflow", "skip", "run-1"],
                vec!["workflow", "abort", "run-1"],
            ]
        );

        // Logs show runner.log.
        let log = tmp.path().join(".loops/workflow-runs/run-1/runner.log");
        fs::write(&log, "hello log").unwrap();
        state.handle_key(key(KeyCode::Char('o'))).unwrap();
        assert_eq!(state.input_mode, InputMode::TomlModal);
        assert!(render_state(&state).contains("hello log"));
    }

    #[test]
    fn run_workflow_confirms_then_spawns_and_is_blocked_by_errors() {
        let tmp = TempDir::new().unwrap();
        let ok_toml = SAMPLE_WORKFLOW.replace("ghost", "sample");
        let mut state = workflow_state_with_run(&tmp, None, &ok_toml);
        let fake = Arc::new(FakeSpawner::default());
        state.spawner = fake.clone();

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        let text = render_state(&state);
        assert!(text.contains("Run workflow pipe?"), "{text}");
        assert!(text.contains("workflow/pipe-"));
        state.handle_key(key(KeyCode::Char('y'))).unwrap();
        assert_eq!(
            fake.calls.lock().unwrap().clone(),
            vec![vec!["workflow", "run", "pipe", "--background"]]
        );

        // Missing loop: blocked with the first validation error.
        let tmp2 = TempDir::new().unwrap();
        let mut blocked = workflow_state_with_run(&tmp2, None, SAMPLE_WORKFLOW);
        let fake2 = Arc::new(FakeSpawner::default());
        blocked.spawner = fake2.clone();
        blocked.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert_eq!(blocked.input_mode, InputMode::Normal);
        assert!(blocked
            .status_message
            .as_deref()
            .unwrap_or("")
            .contains("Execution blocked: Step 's2': Loop 'ghost' not found"));
        assert!(fake2.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn editing_a_step_and_saving_writes_the_expected_toml() {
        let tmp = TempDir::new().unwrap();
        let mut state = workflow_state_with_run(&tmp, None, SAMPLE_WORKFLOW);

        // List -> cards -> second step -> modal.
        state.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(state.focus, FocusPane::Inspector);
        state.handle_key(key(KeyCode::Char('j'))).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditorModal);
        let text = render_state(&state);
        assert!(text.contains("Edit step: s2"), "{text}");

        // Field 0: id.
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditingText);
        for _ in 0..2 {
            state.handle_key(key(KeyCode::Backspace)).unwrap();
        }
        type_text(&mut state, "review");
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditorModal);
        // Field 1: loop picker (first loop is `sample`).
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::SelectingOption);
        state.handle_key(key(KeyCode::Enter)).unwrap();
        // Field 2: switch to prompt; field 3: text.
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        type_text(&mut state, "hi");
        state.handle_key(key(KeyCode::Enter)).unwrap();
        // Field 5: on_error -> abort.
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        state.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);

        state.handle_key(key(KeyCode::Char('s'))).unwrap();
        let saved = fs::read_to_string(tmp.path().join(".loops/workflows/pipe.toml")).unwrap();
        assert_eq!(
            saved,
            "name = \"pipe\"\ndescription = \"demo\"\n\n[[steps]]\nid = \"s1\"\nloop = \"sample\"\nprompt = \"Step 1\"\non_escalate = \"pause\"\non_error = \"pause\"\n\n[[steps]]\nid = \"review\"\nloop = \"sample\"\nprompt = \"hi\"\non_escalate = \"pause\"\non_error = \"abort\"\n"
        );
        assert!(!state.active_workflow().unwrap().dirty);
    }

    #[test]
    fn verdict_gate_role_scaffold_and_no_pipeline_editor_seeding() {
        let scaffold = build_role_scaffold("auditor", Provider::Claude, Some("sonnet"), true);
        assert!(scaffold.contains("input.md"));
        assert!(scaffold.contains("deterministic Gate"));
        assert!(scaffold.contains("VERDICT: PASS"));
        assert!(scaffold.contains("VERDICT: RETRY"));

        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("workflows");
        fs::create_dir_all(&pipelines_dir).unwrap();
        fs::write(
            pipelines_dir.join("tmpl.toml"),
            r#"
name = "tmpl"
[[steps]]
id = "s1"
loop = "fast-worker-reviewer"
input_file = ".work/task.md"
"#,
        )
        .unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        // 'e' no longer opens a pipeline step in $EDITOR or seeds its input file.
        state.handle_key(key(KeyCode::Char('e'))).unwrap();
        assert!(state.pending_editor.is_none());
        assert!(!tmp.path().join(".work").join("task.md").exists());
    }

    #[test]
    fn editor_command_parsing_and_raii_terminal_guard_restore_on_failure() {
        let (bin, args) = parse_editor_command(Some("code --wait"), Some("nano")).unwrap();
        assert_eq!(bin, "code");
        assert_eq!(args, vec!["--wait"]);

        let (bin2, args2) = parse_editor_command(None, Some("nvim -u NONE")).unwrap();
        assert_eq!(bin2, "nvim");
        assert_eq!(args2, vec!["-u", "NONE"]);

        let (bin3, args3) = parse_editor_command(Some("  "), None).unwrap();
        assert_eq!(bin3, "vi");
        assert!(args3.is_empty());

        struct MockOps {
            events: Vec<&'static str>,
        }
        impl EditorTerminalOps for MockOps {
            fn suspend(&mut self) -> Result<()> {
                self.events.push("suspend");
                Ok(())
            }
            fn restore(&mut self) -> Result<()> {
                self.events.push("restore");
                Ok(())
            }
        }

        let mut ops = MockOps { events: Vec::new() };
        let res = run_editor_with_ops(
            &mut ops,
            Path::new("/tmp/test.md"),
            None,
            Some("vim"),
            |_bin, _args, _path| bail!("simulated editor crash"),
        );
        assert!(res.is_err());
        assert_eq!(ops.events, vec!["suspend", "restore"]);
    }

    #[test]
    fn pipelines_subtab_checkboxes_and_ascii_flow_diagram() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".loops/loops")).unwrap();
        std::fs::write(
            tmp.path().join(".loops/loops/sample.toml"),
            r#"name = "sample"
max_cycles = 3

[[stages]]
id = "implement"
role = "worker"
edits = true
next = "gate"

[[stages]]
id = "gate"
checks = ["cargo test"]
writes = "gate.log"
on_pass = "review"
on_fail = "implement"

[[stages]]
id = "review"
role = "reviewer"
reads = ["current.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#,
        )
        .unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        let backend = ratatui::backend::TestBackend::new(120, 35);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();

        // Sub-tab [2] is labeled Loops; Pipelines is not shown
        terminal
            .draw(|f| state.render(f, f.area(), &Theme::default(), &mut HitMap::default()))
            .unwrap();
        let text_pipelines: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text_pipelines.contains("[2] Loops") && text_pipelines.contains("[3] Blocks"),
            "missing sub-tab labels"
        );
        assert!(!text_pipelines.contains("Pipelines"));

        // Switch to Loops and select "sample"
        state.sub_tab = WorkflowSubTab::Loops;
        if let Some(idx) = state.loops.iter().position(|l| l.name == "sample") {
            state.active_loop_idx = idx;
        }
        state.selected_stage_idx = 0;

        terminal
            .draw(|f| state.render(f, f.area(), &Theme::default(), &mut HitMap::default()))
            .unwrap();
        let text_loops: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text_loops.contains("START ──▶ [implement]"), "{text_loops}");
        assert!(text_loops.contains("STAGES (3)"), "{text_loops}");

        let lp = state.active_loop().unwrap();
        let diagram: String = render_loop_flow_diagram(&lp.stages, &Theme::default())
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            diagram.contains("[implement] (worker)  next ──▶ gate"),
            "diagram:\n{diagram}"
        );
        assert!(
            diagram.contains("[gate] (GATE)  PASS ──▶ review  │  FAIL ↺ implement"),
            "diagram:\n{diagram}"
        );
        assert!(
            diagram.contains("[review] (reviewer)  PASS ──▶ done  │  RETRY ↺ implement"),
            "diagram:\n{diagram}"
        );
    }

    #[test]
    fn legacy_loop_in_workflows_dir_warns_and_is_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".loops/workflows");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("old.toml"),
            "name = \"old\"\n\n[[stages]]\nid = \"a\"\n",
        )
        .unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        assert_eq!(state.status_message.as_deref(), Some(OLD_LAYOUT_MESSAGE));
        state.sub_tab = WorkflowSubTab::Workflows;
        assert!(state.workflows.iter().any(|w| w.name == "old" && w.legacy));
        assert!(render_state(&state).contains("legacy loop file"));
    }

    #[test]
    fn old_pipelines_dir_triggers_warning() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".loops/pipelines")).unwrap();
        assert!(old_layout_detected(tmp.path()));
        let clean = tempfile::tempdir().unwrap();
        assert!(!old_layout_detected(clean.path()));
    }

    fn loop_state_with(tmp: &TempDir, name: &str, body: &str) -> WorkflowTuiState {
        let dir = tmp.path().join(".loops").join("loops");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.toml")), body).unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.active_loop_idx = state.loops.iter().position(|l| l.name == name).unwrap();
        state
    }

    const SAMPLE_LOOP: &str = r#"name = "sample"
max_cycles = 3

[[stages]]
id = "plan"
role = "planner"
writes = "design.md"
next = "implement"

[[stages]]
id = "implement"
role = "worker"
reads = ["input.md"]
edits = true
next = "gate"

[[stages]]
id = "gate"
checks = ["cargo test"]
writes = "gate.log"
on_pass = "review"
on_fail = "implement"

[[stages]]
id = "review"
role = "reviewer"
reads = ["current.diff"]
writes = "review.md"
verdict_gate = true
on_pass = "done"
on_retry = "implement"
"#;

    #[test]
    fn validation_box_border_color_follows_the_three_states() {
        let theme = Theme::default();
        let tmp = TempDir::new().unwrap();

        let ok = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        let broken = loop_state_with(
            &tmp,
            "broken",
            "name = \"broken\"\n[[stages]]\nid = \"a\"\nrole = \"nonexistent-role\"\nnext = \"done\"\n",
        );
        let mut warn = ok.clone();
        warn.loops[warn.active_loop_idx]
            .validation
            .warnings
            .push(ValidationIssue {
                code: "test".into(),
                stage_id: Some("plan".into()),
                field: None,
                message: "heads up".into(),
            });

        for (state, color, title) in [
            (&ok, theme.success, "✓ Valid loop (4 reachable stages)"),
            (&warn, theme.warning, "▲ Valid loop (1 warnings)"),
            (&broken, theme.danger, "✗ Invalid loop ("),
        ] {
            let backend = TestBackend::new(140, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| state.render(f, f.area(), &theme, &mut HitMap::default()))
                .unwrap();
            let text = buffer_to_text(terminal.backend());
            assert!(text.contains(title), "missing {title}:\n{text}");
            assert!(text.contains("timeout="), "{text}");
            // The box's top-left corner sits right below the 2-line header.
            let buf = terminal.backend().buffer();
            let mut found = false;
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    let c = &buf[(x, y)];
                    if c.symbol() == "┌" && c.fg == color {
                        found = true;
                    }
                }
            }
            assert!(found, "no corner with validation color for {title}");
        }
    }

    #[test]
    fn flow_diagram_snapshot_for_planner_worker_reviewer_shape() {
        let tmp = TempDir::new().unwrap();
        let state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        let lines: Vec<String> =
            render_loop_flow_diagram(&state.active_loop().unwrap().stages, &Theme::default())
                .into_iter()
                .map(|l| l.to_string())
                .collect();
        assert_eq!(
            lines,
            vec![
                "START ──▶ [plan]",
                "  [plan] (planner)  next ──▶ implement",
                "  [implement] (worker)  next ──▶ gate",
                "  [gate] (GATE)  PASS ──▶ review  │  FAIL ↺ implement",
                "  [review] (reviewer)  PASS ──▶ done  │  RETRY ↺ implement",
            ]
        );
    }

    #[test]
    fn each_stage_gets_a_card_with_the_right_chips() {
        let tmp = TempDir::new().unwrap();
        let state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        let backend = TestBackend::new(140, 60);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| state.render(f, f.area(), &Theme::default(), &mut HitMap::default()))
            .unwrap();
        let text = buffer_to_text(terminal.backend());
        assert!(text.contains("STAGES (4)"), "{text}");
        for needle in [
            "ROLE: planner",
            "ROLE: worker",
            "COMMAND GATE",
            "ROLE: reviewer",
            "edits=true",
            "verdict_gate",
            "cmd: cargo test",
            "reads: [input.md] · writes: -",
        ] {
            assert!(text.contains(needle), "missing {needle}:\n{text}");
        }
        assert_eq!(text.matches("ROLE: ").count(), 3);
        assert_eq!(text.matches("COMMAND GATE").count(), 1);
    }

    #[test]
    fn j_k_walk_the_loops_list_and_tab_toggles_to_the_cards() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        assert!(state.loops.len() > 1);
        state.active_loop_idx = 0;
        state.handle_key(key(KeyCode::Char('j'))).unwrap();
        assert_eq!(state.active_loop_idx, 1);
        state.handle_key(key(KeyCode::Char('k'))).unwrap();
        assert_eq!(state.active_loop_idx, 0);
        // `[` / `]` no longer cycle files.
        state.handle_key(key(KeyCode::Char(']'))).unwrap();
        assert_eq!(state.active_loop_idx, 0);

        state.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(state.focus, FocusPane::Inspector);
        state.handle_key(key(KeyCode::Char('j'))).unwrap();
        assert_eq!(state.selected_stage_idx, 1);
        assert_eq!(state.active_loop_idx, 0);
        state.handle_key(key(KeyCode::Tab)).unwrap();
        assert_eq!(state.focus, FocusPane::LeftList);
    }

    fn click_at(state: &mut WorkflowTuiState, label: &str) {
        let backend = TestBackend::new(160, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hits = HitMap::default();
        terminal
            .draw(|f| state.render(f, f.area(), &Theme::default(), &mut hits))
            .unwrap();
        let text = buffer_to_text(terminal.backend());
        let (row, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(label))
            .unwrap_or_else(|| panic!("{label} not rendered"));
        let col = line.chars().take_while(|_| true).collect::<Vec<_>>();
        let byte = line.find(label).unwrap();
        let col = line[..byte].chars().count().min(col.len()) as u16;
        match hits.hit_test(col, row as u16) {
            Some(HitTarget::Action(ActionId::Loops(a))) => state.handle_action(*a),
            other => panic!("no loop action at {label}: {other:?}"),
        }
    }

    #[test]
    fn enter_opens_stage_editor_and_esc_returns_to_cards() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        state.handle_key(key(KeyCode::Tab)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditorModal);
        assert!(render_state(&state).contains("Edit stage: plan"));
        // Nested picker returns to the editor on Esc.
        state.handle_key(key(KeyCode::Down)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::SelectingOption);
        state.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(state.input_mode, InputMode::EditorModal);
        state.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);
        assert_eq!(state.focus, FocusPane::Inspector);
        // Header opens loop settings.
        state.handle_key(key(KeyCode::Up)).unwrap();
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert!(render_state(&state).contains("Loop settings"));
        state.handle_key(key(KeyCode::Esc)).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);
    }

    #[test]
    fn max_cycles_saturates_and_marks_dirty() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        assert!(!state.active_loop().unwrap().dirty);
        state.handle_key(key(KeyCode::Char('+'))).unwrap();
        assert_eq!(state.active_loop().unwrap().max_cycles, 4);
        assert!(state.active_loop().unwrap().dirty);
        for _ in 0..30 {
            state.handle_key(key(KeyCode::Char('+'))).unwrap();
        }
        assert_eq!(state.active_loop().unwrap().max_cycles, 20);
        for _ in 0..30 {
            state.handle_key(key(KeyCode::Char('-'))).unwrap();
        }
        assert_eq!(state.active_loop().unwrap().max_cycles, 1);
    }

    #[test]
    fn clicks_and_keys_reach_the_same_four_actions() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        click_at(&mut state, "[+]");
        assert_eq!(state.active_loop().unwrap().max_cycles, 4);
        click_at(&mut state, "[-]");
        assert_eq!(state.active_loop().unwrap().max_cycles, 3);

        click_at(&mut state, "[+ LLM Stage]");
        assert_eq!(state.input_mode, InputMode::SelectingOption);
        assert_eq!(state.option_picker.as_ref().unwrap().selected, 0);
        state.handle_key(key(KeyCode::Esc)).unwrap();
        state.handle_key(key(KeyCode::Char('L'))).unwrap();
        assert_eq!(state.option_picker.as_ref().unwrap().selected, 0);
        state.handle_key(key(KeyCode::Esc)).unwrap();

        click_at(&mut state, "[+ Gate Stage]");
        assert_eq!(state.option_picker.as_ref().unwrap().selected, 1);
        state.handle_key(key(KeyCode::Esc)).unwrap();
        state.handle_key(key(KeyCode::Char('G'))).unwrap();
        assert_eq!(state.option_picker.as_ref().unwrap().selected, 1);
        state.handle_key(key(KeyCode::Esc)).unwrap();

        click_at(&mut state, "[Remove]");
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        state.handle_key(key(KeyCode::Char('n'))).unwrap();
        state.handle_key(key(KeyCode::Char('d'))).unwrap();
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        state.handle_key(key(KeyCode::Char('n'))).unwrap();

        click_at(&mut state, "[TOML]");
        assert_eq!(state.input_mode, InputMode::TomlModal);
    }

    #[derive(Debug, Default)]
    struct FakeSpawner {
        calls: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl Spawner for FakeSpawner {
        fn spawn(&self, _cwd: &Path, args: &[String]) -> Result<()> {
            self.calls.lock().unwrap().push(args.to_vec());
            Ok(())
        }
    }

    fn type_text(state: &mut WorkflowTuiState, text: &str) {
        for c in text.chars() {
            state.handle_key(key(KeyCode::Char(c))).unwrap();
        }
    }

    #[test]
    fn run_modal_spawns_prompt_and_input_file_args() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        let fake = Arc::new(FakeSpawner::default());
        state.spawner = fake.clone();
        assert!(state.active_loop().unwrap().validation.is_ok());

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert_eq!(state.input_mode, InputMode::RunModal);
        type_text(&mut state, "do it");
        state.handle_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        state.handle_key(key(KeyCode::Tab)).unwrap();
        type_text(&mut state, "in.md");
        state.handle_key(key(KeyCode::Enter)).unwrap();

        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                vec!["loop", "run", "sample", "do it"],
                vec!["loop", "run", "sample", "--input-file", "in.md"],
            ]
        );
    }

    #[test]
    fn run_is_blocked_by_validation_error_and_by_dirty() {
        let tmp = TempDir::new().unwrap();
        let mut state = loop_state_with(&tmp, "sample", SAMPLE_LOOP);
        let fake = Arc::new(FakeSpawner::default());
        state.spawner = fake.clone();

        // Dirty
        state.loops[state.active_loop_idx].validation = Default::default();
        state.loops[state.active_loop_idx].dirty = true;
        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);
        assert!(state
            .status_message
            .as_deref()
            .unwrap_or("")
            .contains("save first"));

        // Validation error
        state.loops[state.active_loop_idx].dirty = false;
        state.loops[state.active_loop_idx]
            .validation
            .errors
            .push(ValidationIssue {
                code: "x".into(),
                stage_id: None,
                field: None,
                message: "boom".into(),
            });
        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert_eq!(state.input_mode, InputMode::Normal);
        assert!(state
            .status_message
            .as_deref()
            .unwrap_or("")
            .contains("Execution blocked: boom"));
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}
