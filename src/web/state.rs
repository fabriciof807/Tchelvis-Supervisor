use crate::assistant::client::{HttpLlmClient, LlmClient};
use crate::assistant::history::{load_history, Outcome};
use crate::config::{AssistantConfig, CockpitConfig, CockpitPaths};
use crate::git::resolve_git_workspace;
use crate::loops::pipeline::{
    load_pipeline_state, parse_pipeline_toml, FailurePolicy, StepInput, StepOutcomeStatus,
    WorkflowRunState,
};
use crate::loops::state::load_state;
use crate::loops::workflow::{
    parse_gate_template, parse_workflow_unresolved, validate_loop_for_tui, GateMode,
    UnresolvedWorkflow, DEFAULT_ROLES, PRESET_WORKFLOWS,
};
use crate::orch::store::OrchStore;
use crate::tui::launch::{ProcessSpawner, Spawner};
use crate::tui::projects::{
    canonical_or_normalized, discover_projects, project_of_run, ProjectKey,
};
use crate::web::dto::{
    AssistantMessageDto, GateTemplateDefDto, LoopDefDto, LoopRunRecordDto, LoopStageExecutionDto,
    LoopValidationReportDto, ProjectInfoDto, RoleDefDto, RunLogEntryDto, StageDefDto,
    ValidationIssueDto, WorkflowDefDto, WorkflowRunStateDto, WorkflowStepDefDto, WorkspaceStateDto,
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_LOOP_RUNS: usize = 50;
const MAX_LOG_BYTES: usize = 64 * 1024;

pub type LlmFactory =
    Arc<dyn Fn(&AssistantConfig, Option<&str>) -> Box<dyn LlmClient> + Send + Sync>;

pub struct WebAppState {
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub paths: CockpitPaths,
    pub config: CockpitConfig,
    pub allowed_host: String,
    pub spawner: Arc<dyn Spawner>,
    pub llm_factory: LlmFactory,
}

impl WebAppState {
    pub fn new(
        repo_root: PathBuf,
        db_path: PathBuf,
        paths: CockpitPaths,
        config: CockpitConfig,
        allowed_host: String,
    ) -> Self {
        Self {
            repo_root,
            db_path,
            paths,
            config,
            allowed_host,
            spawner: Arc::new(ProcessSpawner::default()),
            llm_factory: Arc::new(|cfg, api_key| {
                Box::new(HttpLlmClient::new(
                    cfg.clone(),
                    api_key.map(ToString::to_string),
                ))
            }),
        }
    }
}

pub fn build_workspace_state(state: &WebAppState) -> Result<WorkspaceStateDto> {
    let store = OrchStore::open(&state.db_path)?;
    let canonical_current = canonical_or_normalized(&state.repo_root);
    let git_info = resolve_git_workspace(&canonical_current.to_string_lossy());
    let repo_root_str = git_info
        .repo_root
        .clone()
        .unwrap_or_else(|| canonical_current.to_string_lossy().to_string());
    let repo_name = Path::new(&repo_root_str)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| repo_root_str.clone());
    let git_branch = git_info.git_branch.unwrap_or_default();

    let tickets = store.list_tickets(None, None, None)?;
    let mut raw_runs = store.list_loops()?;
    raw_runs.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
    });
    raw_runs.truncate(MAX_LOOP_RUNS);

    let ticket_roots: Vec<String> = tickets.iter().map(|t| t.repo_root.clone()).collect();
    let run_dirs: Vec<String> = raw_runs.iter().map(|r| r.dir.clone()).collect();
    let configured_projects: Vec<PathBuf> = state
        .config
        .projects
        .iter()
        .map(|p| p.path.clone())
        .collect();

    let projects = discover_projects(
        &canonical_current,
        &ticket_roots,
        &run_dirs,
        &configured_projects,
    )
    .into_iter()
    .map(|proj| match proj.key {
        ProjectKey::Repo(p) => ProjectInfoDto {
            is_current: canonical_or_normalized(&p) == canonical_current,
            key: p.to_string_lossy().to_string(),
            label: proj.label,
            is_general: false,
        },
        ProjectKey::General => ProjectInfoDto {
            key: String::new(),
            label: proj.label,
            is_current: false,
            is_general: true,
        },
    })
    .collect();

    let mut ticket_by_run: HashMap<String, String> = HashMap::new();
    for t in &tickets {
        if let Some(ref rid) = t.active_loop_run_id {
            ticket_by_run.insert(rid.clone(), t.id.clone());
        }
    }

    let loop_runs = raw_runs
        .into_iter()
        .map(|run| {
            let run_dir = Path::new(&run.dir);
            let run_state = load_state(run_dir).ok();
            let run_repo_root = match project_of_run(&run.dir) {
                ProjectKey::Repo(p) => p.to_string_lossy().to_string(),
                ProjectKey::General => String::new(),
            };
            let ticket_id = ticket_by_run.get(&run.run_id).cloned();
            let status = run_state
                .as_ref()
                .map(|s| s.status.as_str().to_string())
                .unwrap_or_else(|| run.status.to_ascii_uppercase());
            let branch = run_state
                .as_ref()
                .and_then(|s| s.branch.clone())
                .unwrap_or_default();
            let cycle = run_state.as_ref().map(|s| s.current_cycle).unwrap_or(0);
            let max_cycles = run_state.as_ref().map(|s| s.max_cycles).unwrap_or(0);
            let current_stage = run_state
                .as_ref()
                .and_then(|s| s.active_stage.as_ref().map(|a| a.stage_id.clone()));
            let input_md = fs::read_to_string(run_dir.join("input.md")).unwrap_or_default();
            let report_md = fs::read_to_string(run_dir.join("report.md")).ok();
            let executions = run_state
                .as_ref()
                .map(|s| {
                    s.executions
                        .iter()
                        .map(|exec| LoopStageExecutionDto {
                            stage_id: exec.stage_id.clone(),
                            cycle: exec.cycle,
                            verdict: exec.verdict.map(|v| v.as_str().to_string()),
                            outcome: exec.outcome.clone(),
                            duration_ms: exec.duration_ms,
                            summary: exec
                                .verdict
                                .map(|v| v.as_str().to_string())
                                .or_else(|| exec.error.clone())
                                .unwrap_or_default(),
                            error: exec.error.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let logs = read_run_logs(&run_dir.join("logs"));

            LoopRunRecordDto {
                run_id: run.run_id,
                workflow: run.workflow,
                status,
                ticket_id,
                repo_root: run_repo_root,
                branch,
                cycle,
                max_cycles,
                current_stage,
                input_md,
                executions,
                logs,
                report_md,
                created_at_ms: run.created_at_ms,
                updated_at_ms: run.updated_at_ms,
            }
        })
        .collect();

    let roles = load_roles(&canonical_current);
    let roles_map: BTreeMap<String, String> = roles
        .iter()
        .map(|r| (r.name.clone(), r.content.clone()))
        .collect();

    let loops = load_loops(&canonical_current, &state.paths, &roles_map);
    let workflows = load_workflows(&canonical_current);
    let gate_templates = load_gate_templates(&canonical_current, &state.paths);

    let history = load_history(&store)?;
    let pending_actions = history
        .iter()
        .rev()
        .find(|m| m.outcome == Some(Outcome::Pending))
        .map(|m| m.actions.clone())
        .unwrap_or_default();
    let assistant_messages = history
        .into_iter()
        .map(|m| AssistantMessageDto {
            id: m.id.to_string(),
            role: m.message.role.as_str().to_string(),
            content: m.message.content,
            timestamp_ms: m.created_at_ms,
        })
        .collect();
    let assistant_provider = format!(
        "{} / {}",
        state.config.assistant.provider.as_str(),
        state.config.assistant.model
    );

    Ok(WorkspaceStateDto {
        repo_name,
        repo_root: repo_root_str,
        git_branch,
        projects,
        tickets,
        loop_runs,
        loops,
        workflows,
        roles,
        gate_templates,
        assistant_messages,
        pending_actions,
        assistant_provider,
    })
}

fn read_dir_ext(dir: &Path, ext: &str) -> Vec<(String, PathBuf, String)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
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

fn read_capped_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max_bytes + 1];
    let mut total = 0;
    loop {
        let n = file.read(&mut buf[total..]).ok()?;
        if n == 0 {
            break;
        }
        total += n;
        if total > max_bytes {
            break;
        }
    }
    let truncated = total > max_bytes;
    let slice = &buf[..total.min(max_bytes)];
    let mut text = String::from_utf8_lossy(slice).into_owned();
    if truncated {
        text.push_str("\n... [truncated at 64 KiB]");
    }
    Some(text)
}

fn read_run_logs(logs_dir: &Path) -> Vec<RunLogEntryDto> {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();

    let mut out = Vec::new();
    for path in files {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let stage = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        if let Some(content) = read_capped_utf8(&path, MAX_LOG_BYTES) {
            out.push(RunLogEntryDto {
                file: file_name,
                stage,
                content,
            });
        }
    }
    out
}

fn load_roles(repo_root: &Path) -> Vec<RoleDefDto> {
    let mut by_name: BTreeMap<String, RoleDefDto> = BTreeMap::new();

    for (name, content) in DEFAULT_ROLES {
        by_name.insert(
            (*name).to_string(),
            RoleDefDto {
                name: (*name).to_string(),
                content: (*content).to_string(),
                origin: "built-in".to_string(),
                path: None,
                default_provider_model: None,
                has_verdict_marker: has_verdict_marker(content),
            },
        );
    }

    let repo_roles_dir = repo_root.join(".loops").join("roles");
    for (name, path, content) in read_dir_ext(&repo_roles_dir, "md") {
        by_name.insert(
            name.clone(),
            RoleDefDto {
                name,
                has_verdict_marker: has_verdict_marker(&content),
                content,
                origin: "project".to_string(),
                path: Some(path.to_string_lossy().to_string()),
                default_provider_model: None,
            },
        );
    }

    by_name.into_values().collect()
}

fn has_verdict_marker(content: &str) -> bool {
    content.contains("VERDICT:") || content.to_ascii_lowercase().contains("verdict")
}

fn load_gate_templates(repo_root: &Path, paths: &CockpitPaths) -> Vec<GateTemplateDefDto> {
    let mut by_name: BTreeMap<String, GateTemplateDefDto> = BTreeMap::new();

    let global_gates_dir = paths.config_dir.join("gates");
    for (name, _path, content) in read_dir_ext(&global_gates_dir, "toml") {
        if let Ok(tpl) = parse_gate_template(&content) {
            by_name.insert(
                name,
                GateTemplateDefDto {
                    name: tpl.name,
                    description: tpl.description,
                    checks: tpl.checks,
                    gate_mode: map_gate_mode(tpl.gate_mode).to_string(),
                    writes: tpl.writes,
                    timeout_secs: tpl.timeout_secs,
                    origin: "built-in".to_string(),
                },
            );
        }
    }

    let repo_gates_dir = repo_root.join(".loops").join("gates");
    for (name, _path, content) in read_dir_ext(&repo_gates_dir, "toml") {
        if let Ok(tpl) = parse_gate_template(&content) {
            by_name.insert(
                name,
                GateTemplateDefDto {
                    name: tpl.name,
                    description: tpl.description,
                    checks: tpl.checks,
                    gate_mode: map_gate_mode(tpl.gate_mode).to_string(),
                    writes: tpl.writes,
                    timeout_secs: tpl.timeout_secs,
                    origin: "project".to_string(),
                },
            );
        }
    }

    by_name.into_values().collect()
}

fn load_loops(
    repo_root: &Path,
    paths: &CockpitPaths,
    roles_map: &BTreeMap<String, String>,
) -> Vec<LoopDefDto> {
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();

    let repo_loops_dir = repo_root.join(".loops").join("loops");
    for (_stem, path, raw) in read_dir_ext(&repo_loops_dir, "toml") {
        let dto = build_loop_dto(&raw, "project", Some(path), roles_map);
        seen.insert(dto.name.clone());
        items.push(dto);
    }

    let global_loops_dir = paths.config_dir.join("loops");
    for (_stem, path, raw) in read_dir_ext(&global_loops_dir, "toml") {
        let dto = build_loop_dto(&raw, "preset", Some(path), roles_map);
        if seen.insert(dto.name.clone()) {
            items.push(dto);
        }
    }

    for (_name, raw) in PRESET_WORKFLOWS {
        let dto = build_loop_dto(raw, "preset", None, roles_map);
        if seen.insert(dto.name.clone()) {
            items.push(dto);
        }
    }

    items
}

fn build_loop_dto(
    raw: &str,
    origin: &str,
    path: Option<PathBuf>,
    roles_map: &BTreeMap<String, String>,
) -> LoopDefDto {
    let report = validate_loop_for_tui(raw, roles_map, false);
    let path_str = path.as_ref().map(|p| p.to_string_lossy().to_string());

    match parse_workflow_unresolved(raw) {
        Ok(wf) => {
            let reachable = count_reachable_stages(&wf);
            let stages = wf
                .stages
                .into_iter()
                .map(|s| {
                    let is_gate = s.is_command();
                    StageDefDto {
                        id: s.id,
                        is_gate,
                        role: s.role,
                        provider: s.provider.map(|p| p.as_str().to_string()),
                        model: s.model,
                        command: s.command,
                        checks: s.checks,
                        gate_mode: map_gate_mode(s.gate_mode).to_string(),
                        expect_fail: s.expect_fail,
                        timeout_secs: s.timeout_secs,
                        reads: s.reads,
                        writes: s.writes,
                        edits: s.edits,
                        verdict_gate: s.verdict_gate,
                        next: s.next,
                        on_pass: s.on_pass,
                        on_retry: s.on_retry,
                        on_fail: s.on_fail,
                    }
                })
                .collect();

            LoopDefDto {
                name: wf.name,
                description: wf.description,
                max_cycles: wf.max_cycles,
                stage_timeout_secs: wf.stage_timeout_secs,
                stall_secs: wf.stall_secs,
                tool_stall_secs: wf.tool_stall_secs,
                max_duration_secs: wf.max_duration_secs,
                stages,
                origin: origin.to_string(),
                path: path_str,
                raw_toml: raw.to_string(),
                validation: LoopValidationReportDto {
                    errors: report
                        .errors
                        .into_iter()
                        .map(|e| ValidationIssueDto {
                            code: e.code,
                            stage_id: e.stage_id,
                            field: e.field,
                            message: e.message,
                        })
                        .collect(),
                    warnings: report
                        .warnings
                        .into_iter()
                        .map(|w| ValidationIssueDto {
                            code: w.code,
                            stage_id: w.stage_id,
                            field: w.field,
                            message: w.message,
                        })
                        .collect(),
                    reachable_stages: reachable,
                },
            }
        }
        Err(_) => {
            let fallback_name = path
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("invalid-loop")
                .to_string();
            LoopDefDto {
                name: fallback_name,
                description: String::new(),
                max_cycles: 3,
                stage_timeout_secs: 1800,
                stall_secs: 600,
                tool_stall_secs: 1200,
                max_duration_secs: 7200,
                stages: Vec::new(),
                origin: origin.to_string(),
                path: path_str,
                raw_toml: raw.to_string(),
                validation: LoopValidationReportDto {
                    errors: report
                        .errors
                        .into_iter()
                        .map(|e| ValidationIssueDto {
                            code: e.code,
                            stage_id: e.stage_id,
                            field: e.field,
                            message: e.message,
                        })
                        .collect(),
                    warnings: report
                        .warnings
                        .into_iter()
                        .map(|w| ValidationIssueDto {
                            code: w.code,
                            stage_id: w.stage_id,
                            field: w.field,
                            message: w.message,
                        })
                        .collect(),
                    reachable_stages: 0,
                },
            }
        }
    }
}

fn count_reachable_stages(wf: &UnresolvedWorkflow) -> usize {
    let Some(first) = wf.stages.first() else {
        return 0;
    };
    let stage_ids: BTreeSet<&str> = wf.stages.iter().map(|s| s.id.as_str()).collect();
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    visited.insert(first.id.as_str());
    queue.push_back(first.id.as_str());

    while let Some(cur) = queue.pop_front() {
        let Some(stage) = wf.stages.iter().find(|s| s.id == cur) else {
            continue;
        };
        let edges = [
            stage.next.as_deref(),
            stage.on_pass.as_deref(),
            stage.on_retry.as_deref(),
            stage.on_fail.as_deref(),
        ];
        for edge in edges.into_iter().flatten() {
            if edge == "done" || !stage_ids.contains(edge) {
                continue;
            }
            if visited.insert(edge) {
                queue.push_back(edge);
            }
        }
    }
    visited.len()
}

fn map_gate_mode(mode: GateMode) -> &'static str {
    match mode {
        GateMode::FailFast => "fail_fast",
        GateMode::CollectAll => "run_all",
    }
}

fn load_workflows(repo_root: &Path) -> Vec<WorkflowDefDto> {
    let pipelines_dir = repo_root.join(".loops").join("workflows");
    let runs_dir = repo_root.join(".loops").join("workflow-runs");
    let latest_runs = load_latest_workflow_runs(&runs_dir);

    let mut out = Vec::new();
    for (_stem, path, raw) in read_dir_ext(&pipelines_dir, "toml") {
        if let Ok(def) = parse_pipeline_toml(&raw) {
            let run_state = latest_runs.get(&def.name).map(map_workflow_run_state);
            let steps = def
                .steps
                .into_iter()
                .map(|s| {
                    let (input_kind, prompt, input_file) = match s.input {
                        StepInput::Prompt(p) => ("prompt", p, String::new()),
                        StepInput::InputFile(f) => {
                            ("input_file", String::new(), f.to_string_lossy().to_string())
                        }
                    };
                    WorkflowStepDefDto {
                        id: s.id,
                        loop_name: s.loop_name,
                        input_kind: input_kind.to_string(),
                        prompt,
                        input_file,
                        on_escalate: map_failure_policy(s.on_escalate).to_string(),
                        on_error: map_failure_policy(s.on_error).to_string(),
                    }
                })
                .collect();
            out.push(WorkflowDefDto {
                name: def.name,
                description: def.description.unwrap_or_default(),
                path: Some(path.to_string_lossy().to_string()),
                steps,
                run_state,
                legacy: None,
                raw_toml: raw,
            });
        }
    }
    out
}

fn load_latest_workflow_runs(runs_dir: &Path) -> BTreeMap<String, WorkflowRunState> {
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

fn map_workflow_run_state(state: &WorkflowRunState) -> WorkflowRunStateDto {
    let mut step_statuses = BTreeMap::new();
    let mut logs = Vec::new();
    for step in &state.steps {
        let status = match step.status {
            StepOutcomeStatus::Pending => "pending",
            StepOutcomeStatus::Running => "running",
            StepOutcomeStatus::Pass => "pass",
            StepOutcomeStatus::Error => "error",
            StepOutcomeStatus::Escalate => "escalate",
            StepOutcomeStatus::Cancelled => "cancelled",
            StepOutcomeStatus::Skipped => "skipped",
        };
        step_statuses.insert(step.step_id.clone(), status.to_string());
        if let Some(ref reason) = step.reason {
            logs.push(format!("[{}] {}", step.step_id, reason));
        }
    }
    WorkflowRunStateDto {
        run_id: state.pipeline_run_id.clone(),
        workflow_name: state.workflow_name.clone(),
        branch: state.branch.clone(),
        status: format!("{:?}", state.status),
        current_step_idx: state.current_step_index,
        step_statuses,
        logs,
        updated_at_ms: state.finished_at_ms.unwrap_or(state.started_at_ms),
    }
}

fn map_failure_policy(policy: FailurePolicy) -> &'static str {
    match policy {
        FailurePolicy::Pause => "pause",
        FailurePolicy::Continue => "continue",
        FailurePolicy::Abort => "abort",
    }
}
