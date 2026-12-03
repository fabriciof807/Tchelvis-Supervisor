use crate::loops::models::{write_default_in_toml_file, load_project_models_from_repo};
use crate::loops::pipeline::{
    load_pipeline_state, parse_pipeline_toml, save_pipeline_state, FailurePolicy,
    PipelineDefinition, StepInput, StepOutcomeStatus, WorkflowRunState, WorkflowRunStatus,
    MAX_PIPELINE_NAME_LEN,
};
use crate::loops::workflow::{
    is_valid_slug, parse_gate_template, parse_model_choice, parse_workflow_unresolved,
    serialize_gate_template, validate_loop_for_tui, GateMode, GateTemplate, LoopValidationReport,
    Provider, UnresolvedStage, UnresolvedWorkflow, ValidationIssue, DEFAULT_ROLES,
    PRESET_WORKFLOWS,
};
use anyhow::{bail, Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const TASK_TEMPLATE_4_SECTIONS: &str = "\
## Objetivo / Sintoma

## Hipótese (opcional)

## Critério de pronto

## Restrições (o que não alterar)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkflowSubTab {
    #[default]
    Pipelines,
    Loops,
    Blocos,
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
}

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
}

impl WorkflowFileDraft {
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("name = {}\n", toml_quote(&self.name)));
        if !self.description.trim().is_empty() {
            out.push_str(&format!("description = {}\n", toml_quote(&self.description)));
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
            out.push_str(&format!("description = {}\n", toml_quote(&self.description)));
        }
        out.push_str(&format!("max_cycles = {}\n", self.max_cycles));
        out.push_str(&format!("stage_timeout_secs = {}\n", self.stage_timeout_secs));
        out.push_str(&format!("stall_secs = {}\n", self.stall_secs));
        out.push_str(&format!("tool_stall_secs = {}\n", self.tool_stall_secs));
        out.push_str(&format!("max_duration_secs = {}\n", self.max_duration_secs));

        for st in &self.stages {
            out.push_str("\n[[stages]]\n");
            out.push_str(&format!("id = {}\n", toml_quote(&st.id)));
            if st.is_gate {
                if st.checks.len() == 1 && st.command.is_some() && st.checks[0] == st.command.as_deref().unwrap_or("") {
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
                out.push_str(&format!("gate_mode = {}\n", toml_quote(st.gate_mode.as_str())));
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
    NewRoleModel {
        name: String,
        provider: Provider,
    },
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
    StageTransition { stage_idx: usize, field: TransitionField },
    StageAddRead(usize),
    StageRemoveRead(usize),
    NewRoleProvider { name: String },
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
    SkipPausedStep(String),
    AbortPausedRun(String),
    CancelRunningWorkflow,
    CopyPresetLoopToRepo(usize),
}

#[derive(Debug, Clone)]
pub struct PendingEditorRequest {
    pub path: PathBuf,
    pub reload_target: EditorReloadTarget,
}

#[derive(Debug, Clone)]
pub enum EditorReloadTarget {
    Role { name: String },
    WorkflowStepInputFile { wf_idx: usize, step_idx: usize },
    WorkflowStepInlinePrompt { wf_idx: usize, step_idx: usize, temp_path: PathBuf },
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

    // Blocos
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

    // Pending external $EDITOR launch
    pub pending_editor: Option<PendingEditorRequest>,

    // Running workflow cancellation
    pub running_workflow_cancel: Option<Arc<AtomicBool>>,
    pub running_workflow_name: Option<String>,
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
            sub_tab: WorkflowSubTab::Pipelines,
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
            pending_editor: None,
            running_workflow_cancel: None,
            running_workflow_name: None,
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
        let model_defaults = load_project_models_from_repo(&self.repo_root)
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
                    default_provider_model: model_defaults
                        .get(*name)
                        .map(format_role_default),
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
                        default_provider_model: model_defaults
                            .get(&name)
                            .map(format_role_default),
                    },
                );
            }
        }

        let repo_roles_dir = self.repo_root.join(".loops").join("roles");
        for (name, path, content) in read_dir_ext(&repo_roles_dir, "md") {
            by_name.insert(
                name.clone(),
                RoleItem {
                    name: name.clone(),
                    has_verdict_marker: content.contains("VERDICT:"),
                    content,
                    origin: ItemOrigin::Repo,
                    path: Some(path),
                    default_provider_model: model_defaults
                        .get(&name)
                        .map(format_role_default),
                },
            );
        }

        self.roles = by_name.into_values().collect();
        self.clamp_bloco_selection();
    }

    pub fn load_gate_templates(&mut self) {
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

        let repo_gates_dir = self.repo_root.join(".loops").join("gates");
        for (name, path, content) in read_dir_ext(&repo_gates_dir, "toml") {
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

        self.gate_templates = by_name.into_values().collect();
        self.clamp_bloco_selection();
    }

    pub fn load_loops(&mut self) {
        let roles_map = self.roles_map();
        let mut items: Vec<LoopFileDraft> = Vec::new();
        let mut seen = BTreeMap::<String, usize>::new();

        let repo_wf_dir = self.repo_root.join(".loops").join("workflows");
        for (_, path, raw) in read_dir_ext(&repo_wf_dir, "toml") {
            if let Some(draft) = build_loop_draft(&raw, ItemOrigin::Repo, Some(path), &roles_map) {
                seen.insert(draft.name.clone(), items.len());
                items.push(draft);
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
        let pipelines_dir = self.repo_root.join(".loops").join("pipelines");
        let runs_dir = self.repo_root.join(".loops").join("pipeline-runs");
        let latest_runs = load_latest_runs_by_workflow(&runs_dir);

        let mut items = Vec::new();
        for (_, path, raw) in read_dir_ext(&pipelines_dir, "toml") {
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
                items.push(WorkflowFileDraft {
                    name: def.name,
                    description: def.description.unwrap_or_default(),
                    path,
                    steps,
                    dirty: false,
                    run_state,
                });
            }
        }
        self.workflows = items;
        if self.active_workflow_idx >= self.workflows.len() {
            self.active_workflow_idx = 0;
        }
        self.selected_step_idx = 0;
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
                message: "Workflow não possui nenhum Step.".to_string(),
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
                        message: format!(
                            "Step '{}': Loop '{}' não encontrado",
                            step.id, step.loop_name
                        ),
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
            WorkflowSubTab::Pipelines => self.workflow_validation_report(),
            WorkflowSubTab::Loops => self
                .active_loop()
                .map(|l| l.validation.clone())
                .unwrap_or_default(),
            WorkflowSubTab::Blocos => {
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
                                        message: "Role não contém marcador 'VERDICT:' (ok para worker/planner, aviso se usado com verdict_gate=true)".to_string(),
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

    /// Handles a key event inside the `Workflows & Loops` tab.
    /// Returns `Ok(true)` only when the user requests quitting the entire TUI.
    pub fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        // Modal / non-normal input modes suppress all global shortcuts (`q`, `1..3`, etc.)
        match self.input_mode {
            InputMode::EditingText => {
                self.handle_editing_text_key(key);
                return Ok(false);
            }
            InputMode::SelectingOption => {
                self.handle_selecting_option_key(key);
                return Ok(false);
            }
            InputMode::ConfirmModal => {
                self.handle_confirm_modal_key(key);
                return Ok(false);
            }
            InputMode::TomlModal => {
                self.handle_toml_modal_key(key);
                return Ok(false);
            }
            InputMode::Normal => {}
        }

        // Normal mode shortcuts
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            KeyCode::Char('1') => {
                self.sub_tab = WorkflowSubTab::Pipelines;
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
                self.sub_tab = WorkflowSubTab::Blocos;
                self.focus = FocusPane::LeftList;
                self.inspector_field_idx = 0;
                return Ok(false);
            }
            KeyCode::Char('[') => {
                self.cycle_active_file(false);
                return Ok(false);
            }
            KeyCode::Char(']') => {
                self.cycle_active_file(true);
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
            KeyCode::Char('C') => {
                self.request_cancel();
                return Ok(false);
            }
            KeyCode::Char('r') => {
                self.trigger_resume_paused();
                return Ok(false);
            }
            KeyCode::Char('S') => {
                self.request_skip_paused();
                return Ok(false);
            }
            KeyCode::Char('X') => {
                self.request_abort_paused();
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
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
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

    fn handle_inspector_key(&mut self, key: KeyEvent) {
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
                self.status_message = Some("Edição cancelada.".to_string());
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
                self.status_message = Some("Ação cancelada.".to_string());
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

    fn cycle_active_file(&mut self, forward: bool) {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                if self.workflows.is_empty() {
                    return;
                }
                self.active_workflow_idx = if forward {
                    (self.active_workflow_idx + 1) % self.workflows.len()
                } else if self.active_workflow_idx == 0 {
                    self.workflows.len() - 1
                } else {
                    self.active_workflow_idx - 1
                };
                self.selected_step_idx = 0;
                self.inspector_field_idx = 0;
            }
            WorkflowSubTab::Loops => {
                if self.loops.is_empty() {
                    return;
                }
                self.active_loop_idx = if forward {
                    (self.active_loop_idx + 1) % self.loops.len()
                } else if self.active_loop_idx == 0 {
                    self.loops.len() - 1
                } else {
                    self.active_loop_idx - 1
                };
                self.selected_stage_idx = 0;
                self.inspector_field_idx = 0;
            }
            WorkflowSubTab::Blocos => {}
        }
    }

    fn move_left_selection(&mut self, delta: isize) {
        let len = match self.sub_tab {
            WorkflowSubTab::Pipelines => self
                .active_workflow()
                .map(|w| w.steps.len())
                .unwrap_or(0),
            WorkflowSubTab::Loops => self.active_loop().map(|l| l.stages.len()).unwrap_or(0),
            WorkflowSubTab::Blocos => self.roles.len() + self.gate_templates.len(),
        };
        if len == 0 {
            return;
        }
        let cur = match self.sub_tab {
            WorkflowSubTab::Pipelines => self.selected_step_idx,
            WorkflowSubTab::Loops => self.selected_stage_idx,
            WorkflowSubTab::Blocos => self.selected_bloco_idx,
        };
        let next = if delta < 0 {
            if cur == 0 { len - 1 } else { cur - 1 }
        } else {
            (cur + 1) % len
        };
        match self.sub_tab {
            WorkflowSubTab::Pipelines => self.selected_step_idx = next,
            WorkflowSubTab::Loops => self.selected_stage_idx = next,
            WorkflowSubTab::Blocos => {
                self.selected_bloco_idx = next;
                self.role_preview_scroll = 0;
            }
        }
        self.inspector_field_idx = 0;
    }

    fn reorder_selected(&mut self, delta: isize) {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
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
                    self.status_message = Some(format!("Step movido para posição {}.", target + 1));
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
                    self.status_message = Some(format!("Stage movido para posição {}.", target + 1));
                }
            }
            WorkflowSubTab::Blocos => {}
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
            WorkflowSubTab::Pipelines => self
                .active_workflow()
                .map(|w| w.to_toml())
                .unwrap_or_else(|| "# Nenhum Workflow carregado".to_string()),
            WorkflowSubTab::Loops => self
                .active_loop()
                .map(|l| l.to_toml())
                .unwrap_or_else(|| "# Nenhum Loop carregado".to_string()),
            WorkflowSubTab::Blocos => {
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
        self.toml_modal_scroll = 0;
        self.input_mode = InputMode::TomlModal;
    }

    fn save_active_item(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                let Some(wf) = self.workflows.get_mut(self.active_workflow_idx) else {
                    return;
                };
                if let Err(err) = wf.to_pipeline_definition() {
                    self.status_message = Some(format!("Erro ao validar Workflow: {err}"));
                    return;
                }
                let toml_str = wf.to_toml();
                match ensure_dir_no_symlink(&self.repo_root, &[".loops", "pipelines"]).and_then(
                    |dir| {
                        let path = dir.join(format!("{}.toml", wf.name));
                        atomic_write_no_symlink(&path, &toml_str, 0o644)?;
                        Ok(path)
                    },
                ) {
                    Ok(path) => {
                        wf.path = path.clone();
                        wf.dirty = false;
                        self.status_message = Some(format!("Workflow salvo em {}", path.display()));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Falha ao salvar Workflow: {err}"));
                    }
                }
            }
            WorkflowSubTab::Loops => {
                let Some(lp) = self.loops.get(self.active_loop_idx) else {
                    return;
                };
                if lp.origin == ItemOrigin::Preset {
                    self.confirm_prompt = Some((
                        format!(
                            "Preset '{}' será copiado para .loops/workflows/{}.toml. Confirmar? [y/N]",
                            lp.name, lp.name
                        ),
                        ConfirmAction::CopyPresetLoopToRepo(self.active_loop_idx),
                    ));
                    self.input_mode = InputMode::ConfirmModal;
                    return;
                }
                let toml_str = lp.to_toml();
                let name = lp.name.clone();
                match ensure_dir_no_symlink(&self.repo_root, &[".loops", "workflows"]).and_then(
                    |dir| {
                        let path = dir.join(format!("{name}.toml"));
                        atomic_write_no_symlink(&path, &toml_str, 0o644)?;
                        Ok(path)
                    },
                ) {
                    Ok(path) => {
                        if let Some(lp_mut) = self.loops.get_mut(self.active_loop_idx) {
                            lp_mut.path = Some(path.clone());
                            lp_mut.origin = ItemOrigin::Repo;
                            lp_mut.dirty = false;
                        }
                        self.status_message = Some(format!("Loop salvo em {}", path.display()));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Falha ao salvar Loop: {err}"));
                    }
                }
            }
            WorkflowSubTab::Blocos => {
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
                                    self.status_message = Some(format!(
                                        "Template de Gate salvo em {}",
                                        path.display()
                                    ));
                                }
                                Err(err) => {
                                    self.status_message =
                                        Some(format!("Falha ao salvar template: {err}"));
                                }
                            }
                        }
                        Err(err) => {
                            self.status_message = Some(format!("Template inválido: {err}"));
                        }
                    }
                }
            }
        }
    }

    fn start_create_new(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                self.begin_text_edit(
                    "Novo Workflow (slug [a-z0-9-]+):".to_string(),
                    String::new(),
                    EditTarget::NewWorkflowName,
                );
            }
            WorkflowSubTab::Loops => {
                self.begin_text_edit(
                    "Novo Loop (slug [a-z0-9-]+):".to_string(),
                    String::new(),
                    EditTarget::NewLoopName,
                );
            }
            WorkflowSubTab::Blocos => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::GateTemplate(_)) => {
                        self.begin_text_edit(
                            "Novo Template de Gate (slug [a-z0-9-]+):".to_string(),
                            String::new(),
                            EditTarget::NewGateName,
                        );
                    }
                    _ => {
                        self.begin_text_edit(
                            "Novo Role (slug [a-z0-9-]+, <= 32):".to_string(),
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
            WorkflowSubTab::Pipelines => {
                let Some(wf) = self.active_workflow_mut() else {
                    self.status_message = Some("Crie ou selecione um Workflow primeiro (n).".to_string());
                    return;
                };
                let next_num = wf.steps.len() + 1;
                let mut step_id = format!("step-{next_num}");
                while wf.steps.iter().any(|s| s.id == step_id) {
                    step_id.push('a');
                }
                wf.steps.push(WorkflowStepDraft {
                    id: step_id,
                    ..Default::default()
                });
                wf.dirty = true;
                self.selected_step_idx = wf.steps.len() - 1;
                self.status_message = Some("Novo Step adicionado.".to_string());
            }
            WorkflowSubTab::Loops => {
                if self.active_loop().is_none() {
                    return;
                }
                self.option_picker = Some(OptionPicker {
                    title: "Adicionar Stage".to_string(),
                    options: vec![
                        "Stage LLM (Role)".to_string(),
                        "Stage Gate (Vazio)".to_string(),
                        "Stage Gate (A partir de Template)".to_string(),
                    ],
                    selected: 0,
                    kind: OptionPickerKind::LoopAddStageKind,
                });
                self.input_mode = InputMode::SelectingOption;
            }
            WorkflowSubTab::Blocos => {
                self.begin_text_edit(
                    "Novo Template de Gate (slug [a-z0-9-]+):".to_string(),
                    String::new(),
                    EditTarget::NewGateName,
                );
            }
        }
    }

    fn request_delete_item(&mut self) {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                let Some(wf) = self.active_workflow() else {
                    return;
                };
                if wf.steps.len() <= 1 {
                    self.status_message =
                        Some("Workflow deve ter pelo menos 1 Step.".to_string());
                    return;
                }
                let idx = self.selected_step_idx;
                if let Some(step) = wf.steps.get(idx) {
                    self.confirm_prompt = Some((
                        format!("Remover Step '{}'? [y/N]", step.id),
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
                        format!("Remover Stage '{}'? [y/N]", st.id),
                        ConfirmAction::DeleteLoopStage(idx),
                    ));
                    self.input_mode = InputMode::ConfirmModal;
                }
            }
            WorkflowSubTab::Blocos => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::Role(idx)) => {
                        let Some(role) = self.roles.get(*idx) else {
                            return;
                        };
                        if role.origin == ItemOrigin::BuiltIn {
                            self.status_message =
                                Some("Role built-in puro não pode ser removido.".to_string());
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
                                "Role '{}' referenciado por Loops: {}",
                                role.name,
                                referencing.join(", ")
                            ));
                            return;
                        }
                        self.confirm_prompt = Some((
                            format!("Remover Role '{}'? [y/N]", role.name),
                            ConfirmAction::DeleteRole(*idx),
                        ));
                        self.input_mode = InputMode::ConfirmModal;
                    }
                    Some(BlocoEntry::GateTemplate(idx)) => {
                        if let Some(tpl) = self.gate_templates.get(*idx) {
                            self.confirm_prompt = Some((
                                format!("Remover Template de Gate '{}'? [y/N]", tpl.template.name),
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
            WorkflowSubTab::Pipelines => {
                let wf_idx = self.active_workflow_idx;
                let step_idx = self.selected_step_idx;
                let Some(wf) = self.workflows.get(wf_idx) else {
                    return;
                };
                let Some(step) = wf.steps.get(step_idx) else {
                    return;
                };
                match step.input_kind {
                    StepInputKind::InputFile => {
                        let rel = step.input_file.trim();
                        if rel.is_empty() {
                            self.status_message =
                                Some("Defina um caminho em input_file antes de abrir no $EDITOR.".to_string());
                            return;
                        }
                        let target_path = self.repo_root.join(rel);
                        let needs_seed = match fs::read_to_string(&target_path) {
                            Ok(existing) => existing.trim().is_empty(),
                            Err(_) => true,
                        };
                        if needs_seed {
                            if let Some(parent) = target_path.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            if let Err(err) = atomic_write_no_symlink(
                                &target_path,
                                TASK_TEMPLATE_4_SECTIONS,
                                0o644,
                            ) {
                                self.status_message =
                                    Some(format!("Erro ao preparar input_file: {err}"));
                                return;
                            }
                        }
                        self.pending_editor = Some(PendingEditorRequest {
                            path: target_path,
                            reload_target: EditorReloadTarget::WorkflowStepInputFile {
                                wf_idx,
                                step_idx,
                            },
                        });
                    }
                    StepInputKind::Prompt => {
                        let initial = if step.prompt.trim().is_empty() {
                            TASK_TEMPLATE_4_SECTIONS.to_string()
                        } else {
                            step.prompt.clone()
                        };
                        match create_secure_temp_md(&self.repo_root, &step.id, &initial) {
                            Ok(temp_path) => {
                                self.pending_editor = Some(PendingEditorRequest {
                                    path: temp_path.clone(),
                                    reload_target: EditorReloadTarget::WorkflowStepInlinePrompt {
                                        wf_idx,
                                        step_idx,
                                        temp_path,
                                    },
                                });
                            }
                            Err(err) => {
                                self.status_message =
                                    Some(format!("Falha ao criar arquivo temporário: {err}"));
                            }
                        }
                    }
                }
            }
            WorkflowSubTab::Blocos => {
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
                        match ensure_dir_no_symlink(&self.repo_root, &[".loops", "roles"])
                            .and_then(|dir| {
                                let p = dir.join(format!("{}.md", role.name));
                                atomic_write_no_symlink(&p, &role.content, 0o644)?;
                                Ok(p)
                            }) {
                            Ok(p) => {
                                self.status_message = Some(format!(
                                    "Role '{}' copiado para {} antes de editar.",
                                    role.name,
                                    p.display()
                                ));
                                self.load_roles();
                                p
                            }
                            Err(err) => {
                                self.status_message =
                                    Some(format!("Falha ao copiar role: {err}"));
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
            WorkflowSubTab::Pipelines => {
                let report = self.workflow_validation_report();
                if !report.is_ok() {
                    let first = report
                        .errors
                        .first()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "erro de validação".to_string());
                    self.status_message = Some(format!("Execução bloqueada: {first}"));
                    return;
                }
                let Some(wf_name) = self.active_workflow().map(|w| w.name.clone()) else {
                    self.status_message = Some("Nenhum Workflow selecionado.".to_string());
                    return;
                };
                if let Some(wf) = self.active_workflow() {
                    if let Err(err) = wf.to_pipeline_definition() {
                        self.status_message = Some(format!("Workflow inválido: {err}"));
                        return;
                    }
                }
                let cancel = Arc::new(AtomicBool::new(false));
                self.running_workflow_cancel = Some(cancel);
                self.running_workflow_name = Some(wf_name.clone());
                self.status_message = Some(format!(
                    "Workflow '{}' iniciado (use [C] para cancelar).",
                    wf_name
                ));
            }
            WorkflowSubTab::Loops => {
                let Some(lp) = self.active_loop() else {
                    self.status_message = Some("Nenhum Loop selecionado.".to_string());
                    return;
                };
                if !lp.validation.is_ok() {
                    let first = lp
                        .validation
                        .errors
                        .first()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "erro de validação".to_string());
                    self.status_message = Some(format!("Execução bloqueada: {first}"));
                    return;
                }
                self.status_message = Some(format!(
                    "Loop '{}' validado e pronto para execução avulsa.",
                    lp.name
                ));
            }
            WorkflowSubTab::Blocos => {}
        }
    }

    fn request_cancel(&mut self) {
        if self.running_workflow_cancel.is_some() {
            self.confirm_prompt = Some((
                "Cancelar execução do Workflow em andamento? [y/N]".to_string(),
                ConfirmAction::CancelRunningWorkflow,
            ));
            self.input_mode = InputMode::ConfirmModal;
        }
    }

    fn trigger_resume_paused(&mut self) {
        if self.sub_tab != WorkflowSubTab::Pipelines {
            return;
        }
        let Some(wf) = self.active_workflow() else {
            return;
        };
        let Some(run) = &wf.run_state else {
            return;
        };
        if run.status != WorkflowRunStatus::Paused {
            return;
        }
        let step_idx = run.current_step_index;
        let current_prompt = wf
            .steps
            .get(step_idx)
            .map(|s| s.prompt.clone())
            .unwrap_or_default();
        let run_id = run.pipeline_run_id.clone();
        self.begin_text_edit(
            format!("Retomar Step {} (editar prompt ou Enter para manter):", step_idx + 1),
            current_prompt,
            EditTarget::ResumeStepPrompt(run_id),
        );
    }

    fn request_skip_paused(&mut self) {
        if self.sub_tab != WorkflowSubTab::Pipelines {
            return;
        }
        let Some(wf) = self.active_workflow() else {
            return;
        };
        let Some(run) = &wf.run_state else {
            return;
        };
        if run.status != WorkflowRunStatus::Paused {
            return;
        }
        self.confirm_prompt = Some((
            format!(
                "Pular Step {} para Step {} (sem auto-commit)? [y/N]",
                run.current_step_index + 1,
                run.current_step_index + 2
            ),
            ConfirmAction::SkipPausedStep(run.pipeline_run_id.clone()),
        ));
        self.input_mode = InputMode::ConfirmModal;
    }

    fn request_abort_paused(&mut self) {
        if self.sub_tab != WorkflowSubTab::Pipelines {
            return;
        }
        let Some(wf) = self.active_workflow() else {
            return;
        };
        let Some(run) = &wf.run_state else {
            return;
        };
        if run.status != WorkflowRunStatus::Paused {
            return;
        }
        self.confirm_prompt = Some((
            "Abortar Workflow pausado? [y/N]".to_string(),
            ConfirmAction::AbortPausedRun(run.pipeline_run_id.clone()),
        ));
        self.input_mode = InputMode::ConfirmModal;
    }

    fn begin_text_edit(&mut self, label: String, initial: String, target: EditTarget) {
        self.text_input_label = label;
        self.text_input_buf = initial;
        self.edit_target = Some(target);
        self.input_mode = InputMode::EditingText;
    }

    fn inspector_field_count(&self) -> usize {
        match self.sub_tab {
            WorkflowSubTab::Pipelines => 7,
            WorkflowSubTab::Loops => {
                let stage_fields = self
                    .active_loop()
                    .and_then(|l| l.stages.get(self.selected_stage_idx))
                    .map(|s| {
                        if s.is_gate {
                            10 + s.checks.len()
                        } else {
                            10
                        }
                    })
                    .unwrap_or(0);
                7 + stage_fields
            }
            WorkflowSubTab::Blocos => {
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
            WorkflowSubTab::Pipelines => self.activate_workflow_field(),
            WorkflowSubTab::Loops => self.activate_loop_field(),
            WorkflowSubTab::Blocos => self.activate_bloco_field(),
        }
    }

    fn activate_workflow_field(&mut self) {
        let step_idx = self.selected_step_idx;
        let Some(step) = self
            .active_workflow()
            .and_then(|w| w.steps.get(step_idx))
            .cloned()
        else {
            return;
        };
        match self.inspector_field_idx {
            0 => {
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
                        title: "Selecionar Loop".to_string(),
                        options,
                        selected,
                        kind: OptionPickerKind::WorkflowStepLoop(step_idx),
                    });
                    self.input_mode = InputMode::SelectingOption;
                }
            }
            1 => {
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
            2 => match step.input_kind {
                StepInputKind::Prompt => self.begin_text_edit(
                    "Prompt inline do Step:".to_string(),
                    step.prompt,
                    EditTarget::WorkflowStepPrompt(step_idx),
                ),
                StepInputKind::InputFile => self.begin_text_edit(
                    "Caminho relativo (input_file):".to_string(),
                    step.input_file,
                    EditTarget::WorkflowStepInputFile(step_idx),
                ),
            },
            3 => {
                let options = vec![
                    "pause (padrão)".to_string(),
                    "continue".to_string(),
                    "abort".to_string(),
                ];
                let selected = match step.on_escalate {
                    FailurePolicy::Pause => 0,
                    FailurePolicy::Continue => 1,
                    FailurePolicy::Abort => 2,
                };
                self.option_picker = Some(OptionPicker {
                    title: "Política on_escalate".to_string(),
                    options,
                    selected,
                    kind: OptionPickerKind::WorkflowStepOnEscalate(step_idx),
                });
                self.input_mode = InputMode::SelectingOption;
            }
            4 => {
                let options = vec![
                    "pause (padrão)".to_string(),
                    "continue".to_string(),
                    "abort".to_string(),
                ];
                let selected = match step.on_error {
                    FailurePolicy::Pause => 0,
                    FailurePolicy::Continue => 1,
                    FailurePolicy::Abort => 2,
                };
                self.option_picker = Some(OptionPicker {
                    title: "Política on_error".to_string(),
                    options,
                    selected,
                    kind: OptionPickerKind::WorkflowStepOnError(step_idx),
                });
                self.input_mode = InputMode::SelectingOption;
            }
            _ => {
                self.status_message =
                    Some("on_pass e on_cancelled são fixos (somente leitura).".to_string());
            }
        }
    }

    fn activate_loop_field(&mut self) {
        let Some(lp) = self.active_loop().cloned() else {
            return;
        };
        let roles = self.roles_map();
        match self.inspector_field_idx {
            0 => self.begin_text_edit(
                "Nome do Loop:".to_string(),
                lp.name,
                EditTarget::LoopGlobalName,
            ),
            1 => self.begin_text_edit(
                "Descrição do Loop:".to_string(),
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
                                selected: if st.gate_mode == GateMode::FailFast { 0 } else { 1 },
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
                            "timeout_secs (vazio = padrão):".to_string(),
                            st.timeout_secs.map(|v| v.to_string()).unwrap_or_default(),
                            EditTarget::StageTimeout(stage_idx),
                        ),
                        4 => self.begin_text_edit(
                            "writes (arquivo de saída):".to_string(),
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
                            "Adicionar check (comando):".to_string(),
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
                                    format!("Editar check[{}]:", check_idx + 1),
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
                                title: "Selecionar Role".to_string(),
                                options,
                                selected,
                                kind: OptionPickerKind::StageRole(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        2 => {
                            let options = vec![
                                "(herdar default)".to_string(),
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
                            "Modelo (vazio = default do role):".to_string(),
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
                            suggestions.push("<digitar outro...>".to_string());
                            self.option_picker = Some(OptionPicker {
                                title: "Adicionar em reads".to_string(),
                                options: suggestions,
                                selected: 0,
                                kind: OptionPickerKind::StageAddRead(stage_idx),
                            });
                            self.input_mode = InputMode::SelectingOption;
                        }
                        5 => {
                            if !st.reads.is_empty() {
                                self.option_picker = Some(OptionPicker {
                                    title: "Remover de reads".to_string(),
                                    options: st.reads,
                                    selected: 0,
                                    kind: OptionPickerKind::StageRemoveRead(stage_idx),
                                });
                                self.input_mode = InputMode::SelectingOption;
                            }
                        }
                        6 => self.begin_text_edit(
                            "writes (vazio = nenhum):".to_string(),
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
                                self.open_transition_picker(
                                    stage_idx,
                                    TransitionField::Next,
                                    true,
                                );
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
            title: "Destino da transição".to_string(),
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
                "Nome do Template de Gate:".to_string(),
                item.template.name,
                EditTarget::GateTemplateName(idx),
            ),
            1 => self.begin_text_edit(
                "Descrição:".to_string(),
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
                "timeout_secs (vazio = padrão):".to_string(),
                item.template
                    .timeout_secs
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                EditTarget::GateTemplateTimeout(idx),
            ),
            5 => self.begin_text_edit(
                "writes (opcional):".to_string(),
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
                    self.status_message = Some(format!("Slug inválido '{slug}'."));
                    return;
                }
                let path = self
                    .repo_root
                    .join(".loops")
                    .join("pipelines")
                    .join(format!("{slug}.toml"));
                let draft = WorkflowFileDraft {
                    name: slug.clone(),
                    description: String::new(),
                    path,
                    steps: vec![WorkflowStepDraft::default()],
                    dirty: true,
                    run_state: None,
                };
                self.workflows.push(draft);
                self.active_workflow_idx = self.workflows.len() - 1;
                self.selected_step_idx = 0;
                self.status_message = Some(format!("Workflow '{slug}' criado (pressione 's' para salvar)."));
            }
            EditTarget::NewLoopName => {
                let slug = val.trim().to_string();
                if !is_valid_slug(&slug, 48) {
                    self.status_message = Some(format!("Slug inválido '{slug}'."));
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
                            .join("workflows")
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
                    self.status_message = Some(format!("Nome de role inválido '{name}'."));
                    return;
                }
                self.option_picker = Some(OptionPicker {
                    title: "Agente / Provedor Base".to_string(),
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
                    title: "Suporta verdict_gate?".to_string(),
                    options: vec!["Não (padrão)".to_string(), "Sim (VERDICT: PASS / RETRY)".to_string()],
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
                    self.status_message = Some(format!("Slug inválido '{name}'."));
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
                self.status_message = Some(format!("Template '{name}' criado (pressione 's' para salvar)."));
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
                let run_dir = self
                    .repo_root
                    .join(".loops")
                    .join("pipeline-runs")
                    .join(&run_id);
                if let Ok(mut state) = load_pipeline_state(&run_dir) {
                    if state.status == WorkflowRunStatus::Paused {
                        let idx = state.current_step_index;
                        if !val.trim().is_empty() {
                            if let Some(s) = state.steps.get_mut(idx) {
                                s.prompt_override = Some(val);
                            }
                        }
                        state.status = WorkflowRunStatus::Running;
                        if let Some(s) = state.steps.get_mut(idx) {
                            s.status = StepOutcomeStatus::Running;
                        }
                        let _ = save_pipeline_state(&run_dir, &state);
                        if let Some(wf) = self.active_workflow_mut() {
                            wf.run_state = Some(state);
                        }
                        self.status_message = Some(format!("Step {} retomado.", idx + 1));
                    }
                }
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
                            Some("Nenhum Template de Gate encontrado em .loops/gates/.".to_string());
                        return;
                    }
                    let options = self
                        .gate_templates
                        .iter()
                        .map(|g| g.template.name.clone())
                        .collect();
                    self.option_picker = Some(OptionPicker {
                        title: "Escolher Template de Gate".to_string(),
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
                if choice == "<digitar outro...>" {
                    self.begin_text_edit(
                        "Nome do artefato em reads:".to_string(),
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
                    format!("Modelo opcional para '{name}' ({provider}) (Enter para pular):"),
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
                            Some(format!("Role '{name}' criado e pronto para $EDITOR."));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Falha ao criar Role: {err}"));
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
                    self.status_message = Some("Step removido.".to_string());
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
                    self.status_message = Some("Stage removido.".to_string());
                }
            }
            ConfirmAction::DeleteRole(idx) => {
                if let Some(role) = self.roles.get(idx).cloned() {
                    if let Some(path) = &role.path {
                        let _ = fs::remove_file(path);
                    }
                    self.load_roles();
                    self.status_message = Some(format!("Role '{}' removido.", role.name));
                }
            }
            ConfirmAction::DeleteGateTemplate(idx) => {
                if let Some(tpl) = self.gate_templates.get(idx).cloned() {
                    let _ = fs::remove_file(&tpl.path);
                    self.load_gate_templates();
                    self.status_message =
                        Some(format!("Template '{}' removido.", tpl.template.name));
                }
            }
            ConfirmAction::SkipPausedStep(run_id) => {
                let run_dir = self
                    .repo_root
                    .join(".loops")
                    .join("pipeline-runs")
                    .join(&run_id);
                if let Ok(mut state) = load_pipeline_state(&run_dir) {
                    if state.status == WorkflowRunStatus::Paused {
                        let idx = state.current_step_index;
                        if let Some(s) = state.steps.get_mut(idx) {
                            s.status = StepOutcomeStatus::Skipped;
                        }
                        state.current_step_index += 1;
                        if state.current_step_index >= state.steps.len() {
                            state.status = WorkflowRunStatus::Completed;
                        } else {
                            state.status = WorkflowRunStatus::Running;
                        }
                        let _ = save_pipeline_state(&run_dir, &state);
                        if let Some(wf) = self.active_workflow_mut() {
                            wf.run_state = Some(state);
                        }
                        self.status_message =
                            Some(format!("Step {} pulado (Skipped).", idx + 1));
                    }
                }
            }
            ConfirmAction::AbortPausedRun(run_id) => {
                let run_dir = self
                    .repo_root
                    .join(".loops")
                    .join("pipeline-runs")
                    .join(&run_id);
                if let Ok(mut state) = load_pipeline_state(&run_dir) {
                    if state.status == WorkflowRunStatus::Paused {
                        state.status = WorkflowRunStatus::Aborted;
                        let _ = save_pipeline_state(&run_dir, &state);
                        if let Some(wf) = self.active_workflow_mut() {
                            wf.run_state = Some(state);
                        }
                        self.status_message = Some("Workflow abortado.".to_string());
                    }
                }
            }
            ConfirmAction::CancelRunningWorkflow => {
                if let Some(flag) = &self.running_workflow_cancel {
                    flag.store(true, Ordering::SeqCst);
                }
                self.running_workflow_cancel = None;
                self.running_workflow_name = None;
                self.status_message = Some("Execução cancelada (CANCELLED).".to_string());
            }
            ConfirmAction::CopyPresetLoopToRepo(idx) => {
                if let Some(lp) = self.loops.get(idx).cloned() {
                    let toml_str = lp.to_toml();
                    if let Ok(dir) = ensure_dir_no_symlink(&self.repo_root, &[".loops", "workflows"])
                    {
                        let path = dir.join(format!("{}.toml", lp.name));
                        if atomic_write_no_symlink(&path, &toml_str, 0o644).is_ok() {
                            if let Some(lp_mut) = self.loops.get_mut(idx) {
                                lp_mut.origin = ItemOrigin::Repo;
                                lp_mut.path = Some(path.clone());
                                lp_mut.dirty = false;
                            }
                            self.status_message =
                                Some(format!("Preset copiado e salvo em {}", path.display()));
                        }
                    }
                }
            }
        }
    }

    /// Renders the `Workflows & Loops` tab body into `area`.
    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Sub-tabs bar
                Constraint::Min(8),    // Main 55/45 split
                Constraint::Length(3), // Contextual footer
            ])
            .split(area);

        self.render_sub_tabs(frame, chunks[0]);

        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(chunks[1]);

        self.render_left_panel(frame, body_chunks[0]);

        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(75), Constraint::Percentage(25)])
            .split(body_chunks[1]);

        self.render_inspector(frame, right_chunks[0]);
        self.render_validation_panel(frame, right_chunks[1]);
        self.render_footer(frame, chunks[2]);

        match self.input_mode {
            InputMode::TomlModal => self.render_toml_modal(frame, area),
            InputMode::ConfirmModal => self.render_confirm_modal(frame, area),
            InputMode::SelectingOption => self.render_option_picker_modal(frame, area),
            InputMode::EditingText => self.render_text_input_modal(frame, area),
            InputMode::Normal => {}
        }
    }

    fn render_sub_tabs(&self, frame: &mut Frame, area: Rect) {
        let tab_style = |active: bool| {
            if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            }
        };
        let line = Line::from(vec![
            Span::raw(" Sub-abas: "),
            Span::styled(" [1] Pipelines ", tab_style(self.sub_tab == WorkflowSubTab::Pipelines)),
            Span::raw(" "),
            Span::styled(" [2] Loops ", tab_style(self.sub_tab == WorkflowSubTab::Loops)),
            Span::raw(" "),
            Span::styled(
                " [3] Blocos (Roles & Gates) ",
                tab_style(self.sub_tab == WorkflowSubTab::Blocos),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_left_panel(&self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(5)])
            .split(area);

        let report = self.active_validation_report();
        let status_badge = if !report.errors.is_empty() {
            Span::styled("✗", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
        } else if !report.warnings.is_empty() {
            Span::styled("▲", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        } else {
            Span::styled("●", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))
        };

        let file_header = match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                if let Some(wf) = self.active_workflow() {
                    let dirty = if wf.dirty { "*" } else { "" };
                    Line::from(vec![
                        Span::raw(" Arquivo [/]: "),
                        Span::styled(
                            format!("{}.toml{dirty} ", wf.name),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        status_badge,
                    ])
                } else {
                    Line::from(" Nenhum Pipeline (.loops/pipelines/*.toml) — pressione [n]")
                }
            }
            WorkflowSubTab::Loops => {
                if let Some(lp) = self.active_loop() {
                    let dirty = if lp.dirty { "*" } else { "" };
                    Line::from(vec![
                        Span::raw(" Loop [/]: "),
                        Span::styled(
                            format!("{}.toml{dirty} [{}] ", lp.name, lp.origin.label()),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        status_badge,
                    ])
                } else {
                    Line::from(" Nenhum Loop — pressione [n]")
                }
            }
            WorkflowSubTab::Blocos => Line::from(vec![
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
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        };

        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                let items: Vec<ListItem> = self
                    .active_workflow()
                    .map(|wf| {
                        wf.steps
                            .iter()
                            .enumerate()
                            .map(|(i, s)| {
                                let summary = match s.input_kind {
                                    StepInputKind::Prompt => {
                                        let first_line = s.prompt.lines().next().unwrap_or("(vazio)");
                                        truncate_str(first_line, 28)
                                    }
                                    StepInputKind::InputFile => format!("file:{}", s.input_file),
                                };
                                let run_badge = wf
                                    .run_state
                                    .as_ref()
                                    .and_then(|rs| rs.steps.get(i))
                                    .map(|rec| {
                                        let st = format!("{:?}", rec.status).to_uppercase();
                                        let commit = if rec.committed_sha.is_some() {
                                            " [auto-commit ✓]"
                                        } else {
                                            ""
                                        };
                                        format!(" [{st}]{commit}")
                                    })
                                    .unwrap_or_default();
                                ListItem::new(format!(
                                    "{}. {} | {} | {} | esc:{} err:{}{}",
                                    i + 1,
                                    s.id,
                                    s.loop_name,
                                    summary,
                                    policy_str(s.on_escalate),
                                    policy_str(s.on_error),
                                    run_badge
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let mut state = ListState::default();
                if !items.is_empty() {
                    state.select(Some(self.selected_step_idx.min(items.len() - 1)));
                }
                let list = List::new(items)
                    .block(
                        Block::default()
                            .title(" Steps (Workflow) ")
                            .borders(Borders::ALL)
                            .border_style(border_style),
                    )
                    .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
                    .highlight_symbol("▶ ");
                frame.render_stateful_widget(list, chunks[1], &mut state);
            }
            WorkflowSubTab::Loops => {
                let items: Vec<ListItem> = self
                    .active_loop()
                    .map(|lp| {
                        lp.stages
                            .iter()
                            .enumerate()
                            .map(|(i, st)| {
                                if st.is_gate {
                                    let exp = if st.expect_fail { " [expect_fail]" } else { "" };
                                    let ed = if st.edits { " [edits]" } else { "" };
                                    ListItem::new(format!(
                                        "{}. {} | gate ({}){} {} -> pass:{} fail:{}",
                                        i + 1,
                                        st.id,
                                        st.gate_mode.as_str(),
                                        exp,
                                        ed,
                                        st.on_pass.as_deref().unwrap_or("-"),
                                        st.on_fail.as_deref().unwrap_or("-")
                                    ))
                                } else {
                                    let prov = st
                                        .provider
                                        .map(|p| p.as_str().to_string())
                                        .unwrap_or_else(|| "default".to_string());
                                    let ed = if st.edits { " [edits]" } else { "" };
                                    let vg = if st.verdict_gate { " [verdict_gate]" } else { "" };
                                    let trans = if st.verdict_gate {
                                        format!(
                                            "pass:{} retry:{}",
                                            st.on_pass.as_deref().unwrap_or("-"),
                                            st.on_retry.as_deref().unwrap_or("-")
                                        )
                                    } else {
                                        format!("next:{}", st.next.as_deref().unwrap_or("-"))
                                    };
                                    ListItem::new(format!(
                                        "{}. {} | {} ({}){}{} | {}",
                                        i + 1,
                                        st.id,
                                        st.role,
                                        prov,
                                        ed,
                                        vg,
                                        trans
                                    ))
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let mut state = ListState::default();
                if !items.is_empty() {
                    state.select(Some(self.selected_stage_idx.min(items.len() - 1)));
                }
                let list = List::new(items)
                    .block(
                        Block::default()
                            .title(" Stages ([[stages]]) ")
                            .borders(Borders::ALL)
                            .border_style(border_style),
                    )
                    .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
                    .highlight_symbol("▶ ");
                frame.render_stateful_widget(list, chunks[1], &mut state);
            }
            WorkflowSubTab::Blocos => {
                let mut items = Vec::new();
                for role in &self.roles {
                    let prov = role
                        .default_provider_model
                        .as_deref()
                        .unwrap_or("default");
                    let vg = if role.has_verdict_marker {
                        " [verdict_gate]"
                    } else {
                        ""
                    };
                    items.push(ListItem::new(format!(
                        "[Role] {} ({}){} [{}]",
                        role.name,
                        prov,
                        vg,
                        role.origin.label()
                    )));
                }
                for tpl in &self.gate_templates {
                    let exp = if tpl.template.expect_fail {
                        " [expect_fail]"
                    } else {
                        ""
                    };
                    items.push(ListItem::new(format!(
                        "[Gate] {} ({}){} [{}]",
                        tpl.template.name,
                        tpl.template.gate_mode.as_str(),
                        exp,
                        tpl.origin.label()
                    )));
                }
                let mut state = ListState::default();
                if !items.is_empty() {
                    state.select(Some(self.selected_bloco_idx.min(items.len() - 1)));
                }
                let list = List::new(items)
                    .block(
                        Block::default()
                            .title(" Blocos: ROLES (.md) & TEMPLATES DE GATE (.toml) ")
                            .borders(Borders::ALL)
                            .border_style(border_style),
                    )
                    .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
                    .highlight_symbol("▶ ");
                frame.render_stateful_widget(list, chunks[1], &mut state);
            }
        }
    }

    fn render_inspector(&self, frame: &mut Frame, area: Rect) {
        let border_style = if self.focus == FocusPane::Inspector {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        };
        let block = Block::default()
            .title(" Inspector ")
            .borders(Borders::ALL)
            .border_style(border_style);

        let mut lines: Vec<Line> = Vec::new();
        let field_line = |idx: usize, label: &str, value: String, focused: bool, selected: usize| {
            let marker = if focused && idx == selected { "▶ " } else { "  " };
            let style = if focused && idx == selected {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(Span::styled(format!("{marker}{label}: {value}"), style))
        };
        let focused = self.focus == FocusPane::Inspector;

        match self.sub_tab {
            WorkflowSubTab::Pipelines => {
                if let Some(wf) = self.active_workflow() {
                    if let Some(run) = &wf.run_state {
                        if run.status == WorkflowRunStatus::Paused {
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "PAUSED no Step {} — [r] Retomar Step {} | [S] Pular N+1 | [X] Abortar",
                                    run.current_step_index + 1,
                                    run.current_step_index + 1
                                ),
                                Style::default()
                                    .fg(Color::Yellow)
                                    .add_modifier(Modifier::BOLD),
                            )));
                            lines.push(Line::from(""));
                        }
                    }
                    if let Some(step) = wf.steps.get(self.selected_step_idx) {
                        lines.push(field_line(0, "Loop (.toml)", step.loop_name.clone(), focused, self.inspector_field_idx));
                        let mode_lbl = match step.input_kind {
                            StepInputKind::Prompt => "Prompt inline",
                            StepInputKind::InputFile => "Arquivo (input_file)",
                        };
                        lines.push(field_line(1, "Modo Tarefa", mode_lbl.to_string(), focused, self.inspector_field_idx));
                        let task_val = match step.input_kind {
                            StepInputKind::Prompt => truncate_str(&step.prompt.replace('\n', " "), 40),
                            StepInputKind::InputFile => step.input_file.clone(),
                        };
                        lines.push(field_line(2, "Tarefa / Input [e=$EDITOR]", task_val, focused, self.inspector_field_idx));
                        lines.push(field_line(3, "on_escalate", policy_str(step.on_escalate).to_string(), focused, self.inspector_field_idx));
                        lines.push(field_line(4, "on_error", policy_str(step.on_error).to_string(), focused, self.inspector_field_idx));
                        lines.push(field_line(
                            5,
                            "on_pass [fixo]",
                            "auto-commit -> próximo step (no-op se limpo)".to_string(),
                            focused,
                            self.inspector_field_idx,
                        ));
                        lines.push(field_line(
                            6,
                            "on_cancelled [fixo]",
                            "stop imediato [bloqueado]".to_string(),
                            focused,
                            self.inspector_field_idx,
                        ));
                    }
                }
            }
            WorkflowSubTab::Loops => {
                if let Some(lp) = self.active_loop() {
                    lines.push(Line::from(Span::styled(
                        "── Fluxo de Transições ──",
                        Style::default().add_modifier(Modifier::BOLD),
                    )));
                    lines.extend(render_loop_flow_diagram(&lp.stages));
                    lines.push(Line::from(Span::styled(
                        "── Globais do Loop ──",
                        Style::default().add_modifier(Modifier::BOLD),
                    )));
                    lines.push(field_line(0, "name", lp.name.clone(), focused, self.inspector_field_idx));
                    lines.push(field_line(1, "description", lp.description.clone(), focused, self.inspector_field_idx));
                    lines.push(field_line(2, "max_cycles", lp.max_cycles.to_string(), focused, self.inspector_field_idx));
                    lines.push(field_line(3, "stage_timeout_secs", lp.stage_timeout_secs.to_string(), focused, self.inspector_field_idx));
                    lines.push(field_line(4, "stall_secs", lp.stall_secs.to_string(), focused, self.inspector_field_idx));
                    lines.push(field_line(5, "tool_stall_secs", lp.tool_stall_secs.to_string(), focused, self.inspector_field_idx));
                    lines.push(field_line(6, "max_duration_secs", lp.max_duration_secs.to_string(), focused, self.inspector_field_idx));

                    if let Some(st) = lp.stages.get(self.selected_stage_idx) {
                        lines.push(Line::from(Span::styled(
                            format!("── Stage: {} ──", st.id),
                            Style::default().add_modifier(Modifier::BOLD),
                        )));
                        lines.push(field_line(7, "id", st.id.clone(), focused, self.inspector_field_idx));
                        if st.is_gate {
                            lines.push(field_line(8, "gate_mode", st.gate_mode.as_str().to_string(), focused, self.inspector_field_idx));
                            lines.push(field_line(9, "expect_fail", format!("[{}]", if st.expect_fail { "x" } else { " " }), focused, self.inspector_field_idx));
                            lines.push(field_line(10, "timeout_secs", st.timeout_secs.map(|v| v.to_string()).unwrap_or_else(|| "(padrão)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(11, "writes", st.writes.clone().unwrap_or_else(|| "(nenhum)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(12, "edits", format!("[{}]", if st.edits { "x" } else { " " }), focused, self.inspector_field_idx));
                            lines.push(field_line(13, "on_pass", st.on_pass.clone().unwrap_or_default(), focused, self.inspector_field_idx));
                            lines.push(field_line(14, "on_fail (max_cycles)", st.on_fail.clone().unwrap_or_default(), focused, self.inspector_field_idx));
                            lines.push(field_line(15, "+ Adicionar check", "[Enter]".to_string(), focused, self.inspector_field_idx));
                            lines.push(field_line(16, "- Remover último check", "[Enter]".to_string(), focused, self.inspector_field_idx));
                            for (ci, chk) in st.checks.iter().enumerate() {
                                lines.push(field_line(17 + ci, &format!("check[{}]", ci + 1), chk.clone(), focused, self.inspector_field_idx));
                            }
                        } else {
                            lines.push(field_line(8, "role", st.role.clone(), focused, self.inspector_field_idx));
                            lines.push(field_line(9, "provider", st.provider.map(|p| p.as_str().to_string()).unwrap_or_else(|| "(default)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(10, "model", st.model.clone().unwrap_or_else(|| "(default)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(11, "+ reads", st.reads.join(", "), focused, self.inspector_field_idx));
                            lines.push(field_line(12, "- remover read", format!("{} itens", st.reads.len()), focused, self.inspector_field_idx));
                            lines.push(field_line(13, "writes", st.writes.clone().unwrap_or_else(|| "(nenhum)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(14, "edits", format!("[{}]", if st.edits { "x" } else { " " }), focused, self.inspector_field_idx));
                            lines.push(field_line(15, "verdict_gate", format!("[{}]", if st.verdict_gate { "x" } else { " " }), focused, self.inspector_field_idx));
                            if st.verdict_gate {
                                lines.push(field_line(16, "on_pass", st.on_pass.clone().unwrap_or_default(), focused, self.inspector_field_idx));
                                lines.push(field_line(17, "on_retry", st.on_retry.clone().unwrap_or_default(), focused, self.inspector_field_idx));
                            } else {
                                lines.push(field_line(16, "next", st.next.clone().unwrap_or_default(), focused, self.inspector_field_idx));
                            }
                        }
                    }
                }
            }
            WorkflowSubTab::Blocos => {
                let entries = self.bloco_entries();
                match entries.get(self.selected_bloco_idx) {
                    Some(BlocoEntry::Role(idx)) => {
                        if let Some(role) = self.roles.get(*idx) {
                            let used_in: Vec<&str> = self
                                .loops
                                .iter()
                                .filter(|l| l.stages.iter().any(|s| !s.is_gate && s.role == role.name))
                                .map(|l| l.name.as_str())
                                .collect();
                            lines.push(Line::from(format!(
                                "Caminho: {}",
                                role.path
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "<built-in>".to_string())
                            )));
                            lines.push(Line::from(format!(
                                "Provedor/Modelo: {}",
                                role.default_provider_model.as_deref().unwrap_or("(default)")
                            )));
                            lines.push(Line::from(format!(
                                "Tag VERDICT:: {}",
                                if role.has_verdict_marker { "presente" } else { "ausente" }
                            )));
                            lines.push(Line::from(format!(
                                "Usado em Loops: {}",
                                if used_in.is_empty() {
                                    "(nenhum)".to_string()
                                } else {
                                    used_in.join(", ")
                                }
                            )));
                            lines.push(Line::from("── Preview Markdown (somente leitura) ──"));
                            for md_line in role.content.lines().skip(self.role_preview_scroll as usize) {
                                lines.push(Line::from(md_line.to_string()));
                            }
                        }
                    }
                    Some(BlocoEntry::GateTemplate(idx)) => {
                        if let Some(item) = self.gate_templates.get(*idx) {
                            lines.push(field_line(0, "name", item.template.name.clone(), focused, self.inspector_field_idx));
                            lines.push(field_line(1, "description", item.template.description.clone(), focused, self.inspector_field_idx));
                            lines.push(field_line(2, "gate_mode", item.template.gate_mode.as_str().to_string(), focused, self.inspector_field_idx));
                            lines.push(field_line(3, "expect_fail", format!("[{}]", if item.template.expect_fail { "x" } else { " " }), focused, self.inspector_field_idx));
                            lines.push(field_line(4, "timeout_secs", item.template.timeout_secs.map(|v| v.to_string()).unwrap_or_else(|| "(padrão)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(5, "writes", item.template.writes.clone().unwrap_or_else(|| "(nenhum)".to_string()), focused, self.inspector_field_idx));
                            lines.push(field_line(6, "+ Adicionar check", "[Enter]".to_string(), focused, self.inspector_field_idx));
                            for (ci, chk) in item.template.checks.iter().enumerate() {
                                lines.push(field_line(7 + ci, &format!("check[{}]", ci + 1), chk.clone(), focused, self.inspector_field_idx));
                            }
                        }
                    }
                    None => {}
                }
            }
        }

        frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
    }

    fn render_validation_panel(&self, frame: &mut Frame, area: Rect) {
        let report = self.active_validation_report();
        let (badge, color) = if !report.errors.is_empty() {
            (format!("✗ INVALID ({} err)", report.errors.len()), Color::Red)
        } else if !report.warnings.is_empty() {
            (
                format!("▲ VALID ({} warn)", report.warnings.len()),
                Color::Yellow,
            )
        } else {
            ("✓ VALID".to_string(), Color::Green)
        };

        let border_style = if self.focus == FocusPane::ValidationLog {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        };

        let mut lines = vec![Line::from(Span::styled(
            badge,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))];
        for err in &report.errors {
            let prefix = err.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("✗ [{prefix}] {}", err.message),
                Style::default().fg(Color::Red),
            )));
        }
        for warn in &report.warnings {
            let prefix = warn.stage_id.as_deref().unwrap_or("loop");
            lines.push(Line::from(Span::styled(
                format!("▲ [{prefix}] {}", warn.message),
                Style::default().fg(Color::Yellow),
            )));
        }

        let para = Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Validação ao vivo ")
                    .borders(Borders::ALL)
                    .border_style(border_style),
            )
            .scroll((self.validation_scroll, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(para, area);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let keys = match self.input_mode {
            InputMode::EditingText => "Editando: digite | Backspace | Enter=Confirmar | Esc=Cancelar",
            InputMode::SelectingOption => "Seletor: [↑/↓ j/k] Escolher | [Enter] Confirmar | [Esc] Cancelar",
            InputMode::ConfirmModal => "Confirmação: [y] Sim | [N/Esc] Não",
            InputMode::TomlModal => "TOML Preview: [↑/↓ j/k] Rolar | [Esc/v/q] Fechar",
            InputMode::Normal => "[1/2/3] Sub-abas | [[]/[]] Arquivo | [j/k] Nav | [J/K] Reordenar | [Tab/Enter] Inspector | [n/a/d] Novo/Add/Del | [s/v] Salvar/TOML | [e] $EDITOR | [R] Rodar | [F1] Dashboard",
        };
        let text = match &self.status_message {
            Some(msg) => format!("{msg}  |  {keys}"),
            None => keys.to_string(),
        };
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(Color::Gray))
                .block(Block::default().borders(Borders::ALL)),
            area,
        );
    }

    fn render_toml_modal(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(80, 80, area);
        frame.render_widget(Clear, popup);
        let para = Paragraph::new(self.toml_modal_content.as_str())
            .block(
                Block::default()
                    .title(" Preview TOML (somente leitura) [Esc/v] ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .scroll((self.toml_modal_scroll, 0));
        frame.render_widget(para, popup);
    }

    fn render_confirm_modal(&self, frame: &mut Frame, area: Rect) {
        let Some((msg, _)) = &self.confirm_prompt else {
            return;
        };
        let popup = centered_rect(60, 22, area);
        frame.render_widget(Clear, popup);
        let para = Paragraph::new(msg.as_str())
            .block(
                Block::default()
                    .title(" Confirmar ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(para, popup);
    }

    fn render_option_picker_modal(&self, frame: &mut Frame, area: Rect) {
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
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
            .highlight_symbol("▶ ");
        frame.render_stateful_widget(list, popup, &mut state);
    }

    fn render_text_input_modal(&self, frame: &mut Frame, area: Rect) {
        let popup = centered_rect(65, 25, area);
        frame.render_widget(Clear, popup);
        let text = format!("{}\n\n> {}_", self.text_input_label, self.text_input_buf);
        let para = Paragraph::new(text)
            .block(
                Block::default()
                    .title(" Entrada de Texto ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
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
        bail!("comando de editor contém byte nulo");
    }

    let parts = split_shell_words(raw)?;
    let (bin, args) = parts
        .split_first()
        .context("comando de editor vazio")?;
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
        bail!("aspas ou escape não fechado no comando do editor");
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

pub fn launch_external_editor<B: Backend>(terminal: &mut Terminal<B>, file_path: &Path) -> Result<()> {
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
                .with_context(|| format!("falha ao iniciar editor '{bin}'"))?;
            if !status.success() {
                bail!("editor '{bin}' retornou status {status}");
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
             ## Responsabilidade\n\
             Revisar criticamente o trabalho realizado cruzando `input.md` com os **comandos exatos e resumos de saída** realmente executados pelo Gate determinístico, identificando requisitos ou casos de borda sem cobertura de teste.\n\n\
             ## Regras de Verificação\n\
             - Confie exclusivamente nas evidências do Gate determinístico (comandos e saídas reais), nunca em afirmações textuais do `worker`.\n\
             - Não se limite a inspecionar `current.diff`: verifique se todos os requisitos de `input.md` possuem verificação determinística correspondente.\n\n\
             ## Saída\n\
             Finalize a resposta com exatamente uma linha:\n\
             - `VERDICT: PASS`\n\
             - `VERDICT: RETRY`\n"
        )
    } else {
        format!(
            "# Role: {name}\n\
             <!-- base: {model_note} | verdict_gate: false -->\n\n\
             ## Responsabilidade\n\
             Executar a tarefa descrita em `input.md` respeitando as restrições do projeto.\n"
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
                    bail!("recusado atravessar symlink em {}", cur.display());
                }
                if !meta.is_dir() {
                    bail!("{} existe e não é diretório", cur.display());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)
                    .with_context(|| format!("falha ao criar {}", cur.display()))?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(cur)
}

fn atomic_write_no_symlink(path: &Path, content: &str, mode: u32) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("recusado sobrescrever symlink {}", path.display());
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
            .with_context(|| format!("falha ao abrir {}", tmp.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn create_secure_temp_md(repo_root: &Path, step_id: &str, content: &str) -> Result<PathBuf> {
    let dir = ensure_dir_no_symlink(repo_root, &[".loops", "tmp"])?;
    let path = dir.join(format!("step-{step_id}-{}.md", std::process::id()));
    atomic_write_no_symlink(&path, content, 0o600)?;
    Ok(path)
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

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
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

pub fn render_loop_flow_diagram(stages: &[StageDraft]) -> Vec<Line<'static>> {
    if stages.is_empty() {
        return vec![Line::from(Span::styled(
            "  (nenhuma etapa definida)",
            Style::default().fg(Color::DarkGray),
        ))];
    }

    let mut forward_parts: Vec<String> = Vec::new();
    let mut return_lines: Vec<Line<'static>> = Vec::new();

    for (idx, st) in stages.iter().enumerate() {
        if idx == 0 {
            forward_parts.push(st.id.clone());
        }
        let next_target = st
            .next
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| st.on_pass.as_deref().filter(|s| !s.is_empty()));
        if let Some(target) = next_target {
            let label = if st.verdict_gate || st.is_gate {
                " ─(pass)─> "
            } else {
                " ─> "
            };
            let next_stage_id = stages.get(idx + 1).map(|s| s.id.as_str());
            if Some(target) == next_stage_id || target == "done" {
                forward_parts.push(format!("{label}{target}"));
            } else {
                return_lines.push(Line::from(Span::styled(
                    format!("  ↩ {} ─(pass)─> {}", st.id, target),
                    Style::default().fg(Color::Cyan),
                )));
            }
        }
        if let Some(retry) = st.on_retry.as_deref().filter(|s| !s.is_empty()) {
            return_lines.push(Line::from(Span::styled(
                format!("  ↩ {} ─(retry)─> {}", st.id, retry),
                Style::default().fg(Color::Yellow),
            )));
        }
        if let Some(fail) = st.on_fail.as_deref().filter(|s| !s.is_empty()) {
            return_lines.push(Line::from(Span::styled(
                format!("  ↩ {} ─(fail)─> {}", st.id, fail),
                Style::default().fg(Color::Red),
            )));
        }
    }

    let mut out = Vec::new();
    out.push(Line::from(Span::styled(
        format!("  {}", forward_parts.concat()),
        Style::default().fg(Color::Green),
    )));
    out.extend(return_lines.into_iter().take(3));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::pipeline::{StepRunRecord, PIPELINE_STATE_SCHEMA_VERSION};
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
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| state.render(f, f.area())).unwrap();
        buffer_to_text(terminal.backend())
    }

    #[test]
    fn subtab_navigation_and_rendering_across_all_three_subtabs() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        assert_eq!(state.sub_tab, WorkflowSubTab::Pipelines);

        let text1 = render_state(&state);
        assert!(text1.contains("[1] Pipelines"));
        assert!(text1.contains("Steps (Workflow)"));

        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Loops);
        let text2 = render_state(&state);
        assert!(text2.contains("Stages ([[stages]])"));
        assert!(text2.contains("Globais do Loop"));

        state.handle_key(key(KeyCode::Char('3'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Blocos);
        let text3 = render_state(&state);
        assert!(text3.contains("ROLES (.md) & TEMPLATES DE GATE (.toml)"));
        assert!(text3.contains("Preview Markdown"));

        state.handle_key(key(KeyCode::Char('1'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Pipelines);
    }

    #[test]
    fn reorder_steps_and_stages_with_j_and_k_preserves_focus() {
        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("pipelines");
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
        assert_eq!(state.selected_step_idx, 0);
        assert_eq!(state.active_workflow().unwrap().steps[0].id, "step-a");

        // Move step-a down with 'J'
        state.handle_key(key(KeyCode::Char('J'))).unwrap();
        assert_eq!(state.selected_step_idx, 1);
        assert_eq!(state.active_workflow().unwrap().steps[0].id, "step-b");
        assert_eq!(state.active_workflow().unwrap().steps[1].id, "step-a");

        // Move step-a back up with 'K'
        state.handle_key(key(KeyCode::Char('K'))).unwrap();
        assert_eq!(state.selected_step_idx, 0);
        assert_eq!(state.active_workflow().unwrap().steps[0].id, "step-a");

        // Now test stage reordering in Loops subtab
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        let first_id = state.active_loop().unwrap().stages[0].id.clone();
        let second_id = state.active_loop().unwrap().stages[1].id.clone();
        state.handle_key(key(KeyCode::Char('J'))).unwrap();
        assert_eq!(state.selected_stage_idx, 1);
        assert_eq!(state.active_loop().unwrap().stages[0].id, second_id);
        assert_eq!(state.active_loop().unwrap().stages[1].id, first_id);
    }

    #[test]
    fn live_validation_blocks_run_on_error_and_warns_without_blocking_on_reviewer_isolation() {
        let tmp = TempDir::new().unwrap();
        let wf_dir = tmp.path().join(".loops").join("workflows");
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
        assert!(rendered_err.contains("✗ INVALID"), "got:\n{rendered_err}");

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert!(
            state
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Execução bloqueada"),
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
        assert!(rendered_warn.contains("▲ VALID"), "got:\n{rendered_warn}");
        assert!(rendered_warn.contains("notes.md"), "got:\n{rendered_warn}");

        state.handle_key(key(KeyCode::Char('R'))).unwrap();
        assert!(
            !state
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Execução bloqueada"),
            "status={:?}",
            state.status_message
        );
    }

    #[test]
    fn expect_fail_toggle_updates_stage_badge_and_toml_serialization() {
        let tmp = TempDir::new().unwrap();
        let wf_dir = tmp.path().join(".loops").join("workflows");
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
        assert!(!state.active_loop().unwrap().to_toml().contains("expect_fail = true"));

        // Focus Inspector and navigate to [x] expect_fail (field idx 9 = 7 globals + 2)
        state.focus = FocusPane::Inspector;
        state.inspector_field_idx = 9;
        state.handle_key(key(KeyCode::Char(' '))).unwrap();

        assert!(state.active_loop().unwrap().stages[0].expect_fail);
        assert!(state.active_loop().unwrap().to_toml().contains("expect_fail = true"));

        let rendered = render_state(&state);
        assert!(rendered.contains("[expect_fail]"), "got:\n{rendered}");
    }

    #[test]
    fn editing_text_suppresses_global_shortcuts_q_and_numbers() {
        let tmp = TempDir::new().unwrap();
        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        state.handle_key(key(KeyCode::Char('2'))).unwrap();
        assert_eq!(state.sub_tab, WorkflowSubTab::Loops);

        // Start editing global description (field 1)
        state.focus = FocusPane::Inspector;
        state.inspector_field_idx = 1;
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
        assert_eq!(state.input_mode, InputMode::Normal);
    }

    #[test]
    fn paused_workflow_resume_skip_and_abort_flows() {
        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("pipelines");
        let run_dir = tmp.path().join(".loops").join("pipeline-runs").join("run-1");
        fs::create_dir_all(&pipelines_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();

        fs::write(
            pipelines_dir.join("pipe.toml"),
            r#"
name = "pipe"
[[steps]]
id = "s1"
loop = "fast-worker-reviewer"
prompt = "Step 1"

[[steps]]
id = "s2"
loop = "fast-worker-reviewer"
prompt = "Step 2"
"#,
        )
        .unwrap();

        let paused_state = WorkflowRunState {
            schema_version: PIPELINE_STATE_SCHEMA_VERSION,
            pipeline_run_id: "run-1".to_string(),
            workflow_name: "pipe".to_string(),
            status: WorkflowRunStatus::Paused,
            branch: "workflow/pipe-run-1".to_string(),
            base_commit: "abc".to_string(),
            current_head_commit: "abc".to_string(),
            current_step_index: 0,
            started_at_ms: 1000,
            finished_at_ms: None,
            steps: vec![
                StepRunRecord {
                    step_index: 0,
                    step_id: "s1".to_string(),
                    loop_name: "fast-worker-reviewer".to_string(),
                    loop_run_id: None,
                    status: StepOutcomeStatus::Error,
                    committed_sha: None,
                    prompt_override: None,
                    reason: Some("failed".to_string()),
                },
                StepRunRecord {
                    step_index: 1,
                    step_id: "s2".to_string(),
                    loop_name: "fast-worker-reviewer".to_string(),
                    loop_run_id: None,
                    status: StepOutcomeStatus::Pending,
                    committed_sha: None,
                    prompt_override: None,
                    reason: None,
                },
            ],
        };
        save_pipeline_state(&run_dir, &paused_state).unwrap();

        let mut state = WorkflowTuiState::new(tmp.path().to_path_buf(), None);
        let rendered = render_state(&state);
        assert!(rendered.contains("PAUSED no Step 1"), "got:\n{rendered}");

        // Test Skip ('S' + 'y')
        state.handle_key(key(KeyCode::Char('S'))).unwrap();
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        state.handle_key(key(KeyCode::Char('y'))).unwrap();
        let reloaded = load_pipeline_state(&run_dir).unwrap();
        assert_eq!(reloaded.steps[0].status, StepOutcomeStatus::Skipped);
        assert_eq!(reloaded.current_step_index, 1);

        // Reset to Paused and test Resume ('r' + Enter)
        save_pipeline_state(&run_dir, &paused_state).unwrap();
        state.reload_all();
        state.handle_key(key(KeyCode::Char('r'))).unwrap();
        assert_eq!(state.input_mode, InputMode::EditingText);
        state.handle_key(key(KeyCode::Enter)).unwrap();
        let resumed = load_pipeline_state(&run_dir).unwrap();
        assert_eq!(resumed.status, WorkflowRunStatus::Running);

        // Reset to Paused and test Abort ('X' + 'y')
        save_pipeline_state(&run_dir, &paused_state).unwrap();
        state.reload_all();
        state.handle_key(key(KeyCode::Char('X'))).unwrap();
        assert_eq!(state.input_mode, InputMode::ConfirmModal);
        state.handle_key(key(KeyCode::Char('y'))).unwrap();
        let aborted = load_pipeline_state(&run_dir).unwrap();
        assert_eq!(aborted.status, WorkflowRunStatus::Aborted);
    }

    #[test]
    fn verdict_gate_role_scaffold_and_step_4_section_template_prepopulation() {
        let scaffold = build_role_scaffold("auditor", Provider::Claude, Some("sonnet"), true);
        assert!(scaffold.contains("input.md"));
        assert!(scaffold.contains("Gate determinístico"));
        assert!(scaffold.contains("VERDICT: PASS"));
        assert!(scaffold.contains("VERDICT: RETRY"));

        let tmp = TempDir::new().unwrap();
        let pipelines_dir = tmp.path().join(".loops").join("pipelines");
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
        state.handle_key(key(KeyCode::Char('e'))).unwrap();
        let req = state.pending_editor.take().expect("pending_editor should be set");
        let seeded = fs::read_to_string(&req.path).unwrap();
        assert!(seeded.contains("## Objetivo / Sintoma"));
        assert!(seeded.contains("## Hipótese (opcional)"));
        assert!(seeded.contains("## Critério de pronto"));
        assert!(seeded.contains("## Restrições (o que não alterar)"));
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
        std::fs::create_dir_all(tmp.path().join(".loops/workflows")).unwrap();
        std::fs::write(
            tmp.path().join(".loops/workflows/sample.toml"),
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

        // Sub-tab [1] is labeled Pipelines
        terminal.draw(|f| state.render(f, f.area())).unwrap();
        let text_pipelines: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text_pipelines.contains("[1] Pipelines"),
            "missing [1] Pipelines label"
        );

        // Switch to Loops and select "sample"
        state.sub_tab = WorkflowSubTab::Loops;
        if let Some(idx) = state.loops.iter().position(|l| l.name == "sample") {
            state.active_loop_idx = idx;
        }
        state.selected_stage_idx = 0;

        terminal.draw(|f| state.render(f, f.area())).unwrap();
        let text_loops: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text_loops.contains("edits: [x]") || text_loops.contains("edits: [ ]"),
            "expected non-duplicated edits checkbox"
        );
        assert!(
            !text_loops.contains("[x] edits: ["),
            "found duplicated [x] edits checkbox"
        );
        assert!(text_loops.contains("Fluxo de Transições"));

        let lp = state.active_loop().unwrap();
        let diagram: String = render_loop_flow_diagram(&lp.stages)
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(diagram.contains("implement ─> gate"), "diagram:\n{diagram}");
        assert!(
            diagram.contains("↩ gate ─(fail)─> implement"),
            "diagram:\n{diagram}"
        );
        assert!(
            diagram.contains("↩ review ─(retry)─> implement"),
            "diagram:\n{diagram}"
        );
    }
}
