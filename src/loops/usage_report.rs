use crate::loops::report::{escape_table_cell, format_duration_ms, sanitize_line};
use crate::loops::state::{
    sum_usage, CostTotal, Execution, ReworkMetrics, RunState, StopLimit, Total,
};
use crate::orch::store::{LoopRunHistoryRecord, LoopStageExecutionRecord, OrchStore};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

pub const USAGE_REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageReportJson {
    pub schema_version: u32,
    pub summary: UsageSummaryJson,
    pub executions: Vec<UsageExecutionJson>,
    pub totals: UsageTotalsJson,
    pub by_role: Vec<UsageGroupJson>,
    pub by_provider_model: Vec<UsageGroupJson>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSwitchJson {
    pub cycle: u32,
    pub stage_id: String,
    pub target_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from_cycle: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSummaryJson {
    pub run_id: String,
    pub workflow: String,
    pub status: String,
    pub current_cycle: u32,
    pub max_cycles: u32,
    pub gate_retries_used: usize,
    pub escalate_count: usize,
    pub fallback_count: usize,
    pub model_switches: Vec<ModelSwitchJson>,
    pub total_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageExecutionJson {
    pub cycle: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_retry: Option<u32>,
    pub cycle_label: String,
    pub stage_id: String,
    pub role: String,
    pub provider_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from_cycle: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,
    pub result_label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageTotalsJson {
    pub executions: usize,
    pub turns: u64,
    pub turns_partial: bool,
    pub input_tokens: u64,
    pub input_tokens_partial: bool,
    pub output_tokens: u64,
    pub output_tokens_partial: bool,
    pub cache_read_tokens: u64,
    pub cache_read_tokens_partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub cost_usd_partial: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageGroupJson {
    pub key: String,
    pub totals: UsageTotalsJson,
}

/// Computes `cache_read / (input + cache_read) * 100.0`, returning `None` when the denominator is 0.
pub(crate) fn compute_cache_hit_pct(input: u64, cache_read: u64) -> Option<f64> {
    let denom = input.saturating_add(cache_read);
    if denom == 0 {
        None
    } else {
        Some((cache_read as f64 / denom as f64) * 100.0)
    }
}

fn format_cache_hit_pct(pct: Option<f64>) -> String {
    match pct {
        Some(v) if v.is_finite() => format!("{v:.1}%"),
        _ => "N/A".to_string(),
    }
}

fn effective_role(exec: &Execution, extra_secrets: &[&str]) -> String {
    let r = sanitize_line(&exec.role, None, extra_secrets);
    if r.is_empty() || (exec.provider.is_none() && r == "command") {
        "command".to_string()
    } else {
        r
    }
}

fn effective_provider_model(exec: &Execution, extra_secrets: &[&str]) -> String {
    match (exec.provider, exec.model.as_deref()) {
        (Some(p), Some(m)) => {
            let clean_m = sanitize_line(m, None, extra_secrets);
            if clean_m.is_empty() {
                p.as_str().to_string()
            } else {
                format!("{p}:{clean_m}")
            }
        }
        (Some(p), None) => p.as_str().to_string(),
        (None, _) => "command".to_string(),
    }
}

fn format_cycle_label(cycle: u32, gate_retry: Option<u32>) -> String {
    match gate_retry {
        Some(r) => format!("c{cycle} (g{r})"),
        None => format!("c{cycle}"),
    }
}

fn build_totals(executions: &[&Execution]) -> UsageTotalsJson {
    let owned: Vec<Execution> = executions.iter().map(|e| (*e).clone()).collect();
    let summed = sum_usage(&owned);
    let duration_ms: u64 = executions.iter().map(|e| e.duration_ms).sum();
    let cache_hit_pct =
        compute_cache_hit_pct(summed.input_tokens.value, summed.cache_read_tokens.value);
    UsageTotalsJson {
        executions: executions.len(),
        turns: summed.turns.value,
        turns_partial: summed.turns.partial,
        input_tokens: summed.input_tokens.value,
        input_tokens_partial: summed.input_tokens.partial,
        output_tokens: summed.output_tokens.value,
        output_tokens_partial: summed.output_tokens.partial,
        cache_read_tokens: summed.cache_read_tokens.value,
        cache_read_tokens_partial: summed.cache_read_tokens.partial,
        cache_hit_pct,
        cost_usd: summed.cost_usd.map(|c| c.value),
        cost_usd_partial: summed.cost_usd.is_some_and(|c| c.partial),
        duration_ms,
    }
}

fn build_groups<'a>(
    executions: &'a [Execution],
    key_fn: impl Fn(&Execution) -> String,
) -> Vec<UsageGroupJson> {
    let mut map: BTreeMap<String, Vec<&'a Execution>> = BTreeMap::new();
    for exec in executions {
        map.entry(key_fn(exec)).or_default().push(exec);
    }
    map.into_iter()
        .map(|(key, group)| UsageGroupJson {
            key,
            totals: build_totals(&group),
        })
        .collect()
}

fn build_result_label(
    outcome: &str,
    verdict: Option<&str>,
    escalated_from_cycle: Option<u32>,
    fallback_from: Option<&str>,
) -> String {
    let mut label = outcome.to_string();
    if let Some(v) = verdict {
        if !label.contains(v) {
            label = format!("{label} ({v})");
        }
    }
    let mut notes = Vec::new();
    if let Some(from_cycle) = escalated_from_cycle {
        notes.push(format!("escalate c{from_cycle}"));
    }
    if let Some(prev) = fallback_from {
        notes.push(format!("fallback de {prev}"));
    }
    if !notes.is_empty() {
        label = format!("{label}; {}", notes.join(", "));
    }
    label
}

fn classify_stop_kind(exec: &Execution) -> Option<String> {
    if let Some(stop) = exec.stop.as_ref() {
        match stop.limit {
            Some(StopLimit::ToolStall) => return Some("tool_stall".to_string()),
            Some(StopLimit::Stall) => {
                return Some(if stop.last_event.is_none() {
                    "zero_output".to_string()
                } else {
                    "stall".to_string()
                });
            }
            None => {}
        }
    }
    if exec.outcome == "ERROR" {
        if let Some(err) = exec.error.as_deref() {
            let lower = err.to_lowercase();
            if lower.contains("sem saída") || lower.contains("zero output") {
                return Some("zero_output".to_string());
            }
        }
    }
    None
}

/// Classifies why an execution stopped, for durable stage history.
pub fn stop_kind_for_execution(exec: &Execution) -> Option<String> {
    classify_stop_kind(exec)
}

/// Builds the structured, sanitized, and secret-redacted usage report for JSON serialization.
pub fn build_usage_json(state: &RunState, extra_secrets: &[&str]) -> UsageReportJson {
    let run_id = sanitize_line(&state.run_id, None, extra_secrets);
    let workflow = sanitize_line(&state.workflow, None, extra_secrets);
    let total_duration_ms = match state.finished_at_ms {
        Some(fin) if fin >= state.started_at_ms => (fin - state.started_at_ms) as u64,
        _ => state.executions.iter().map(|e| e.duration_ms).sum(),
    };

    let gate_retries_used = state
        .executions
        .iter()
        .filter(|e| e.gate_retry.is_some())
        .count();
    let escalate_count = state
        .executions
        .iter()
        .filter(|e| e.escalated_from_cycle.is_some())
        .count();
    let fallback_count = state
        .executions
        .iter()
        .filter(|e| e.fallback_from.is_some())
        .count();

    let model_switches = state
        .executions
        .iter()
        .filter(|e| e.fallback_from.is_some() || e.escalated_from_cycle.is_some())
        .map(|e| ModelSwitchJson {
            cycle: e.cycle,
            stage_id: sanitize_line(&e.stage_id, None, extra_secrets),
            target_model: effective_provider_model(e, extra_secrets),
            escalated_from_cycle: e.escalated_from_cycle,
            fallback_from: e
                .fallback_from
                .as_deref()
                .map(|f| sanitize_line(f, None, extra_secrets)),
            outcome: sanitize_line(&e.outcome, None, extra_secrets),
        })
        .collect();

    let summary = UsageSummaryJson {
        run_id,
        workflow,
        status: state.status.as_str().to_string(),
        current_cycle: state.current_cycle,
        max_cycles: state.max_cycles,
        gate_retries_used,
        escalate_count,
        fallback_count,
        model_switches,
        total_duration_ms,
        started_at_ms: Some(state.started_at_ms),
        finished_at_ms: state.finished_at_ms,
    };

    let executions = state
        .executions
        .iter()
        .map(|exec| {
            let cycle_label = format_cycle_label(exec.cycle, exec.gate_retry);
            let stage_id = sanitize_line(&exec.stage_id, None, extra_secrets);
            let role = effective_role(exec, extra_secrets);
            let provider_model = effective_provider_model(exec, extra_secrets);
            let cache_hit_pct = match (exec.usage.input_tokens, exec.usage.cache_read_tokens) {
                (Some(input), Some(cache)) => compute_cache_hit_pct(input, cache),
                _ => None,
            };
            let outcome = sanitize_line(&exec.outcome, None, extra_secrets);
            let verdict = exec.verdict.map(|v| v.as_str().to_string());
            let fallback_from = exec
                .fallback_from
                .as_deref()
                .map(|f| sanitize_line(f, None, extra_secrets))
                .filter(|f| !f.is_empty());
            let stop_kind = classify_stop_kind(exec);
            let result_label = build_result_label(
                &outcome,
                verdict.as_deref(),
                exec.escalated_from_cycle,
                fallback_from.as_deref(),
            );
            UsageExecutionJson {
                cycle: exec.cycle,
                gate_retry: exec.gate_retry,
                cycle_label,
                stage_id,
                role,
                provider_model,
                turns: exec.usage.turns,
                input_tokens: exec.usage.input_tokens,
                output_tokens: exec.usage.output_tokens,
                cache_read_tokens: exec.usage.cache_read_tokens,
                cache_hit_pct,
                cost_usd: exec.usage.cost_usd.filter(|c| c.is_finite()),
                duration_ms: exec.duration_ms,
                outcome,
                verdict,
                fallback_from,
                escalated_from_cycle: exec.escalated_from_cycle,
                stop_kind,
                failure_kind: crate::loops::routing::failure_kind_for_execution(
                    exec,
                    state.failure_kind,
                )
                .map(|k| k.as_str().to_string()),
                result_label,
            }
        })
        .collect();

    let all_refs: Vec<&Execution> = state.executions.iter().collect();
    let totals = build_totals(&all_refs);
    let by_role = build_groups(&state.executions, |e| effective_role(e, extra_secrets));
    let by_provider_model = build_groups(&state.executions, |e| {
        effective_provider_model(e, extra_secrets)
    });

    UsageReportJson {
        schema_version: USAGE_REPORT_SCHEMA_VERSION,
        summary,
        executions,
        totals,
        by_role,
        by_provider_model,
    }
}

fn format_total(value: u64, partial: bool) -> String {
    Total { value, partial }.format_pt()
}

fn format_cost_total(cost: Option<f64>, partial: bool) -> String {
    match cost {
        Some(v) if v.is_finite() => CostTotal { value: v, partial }.format_usd(),
        _ => "N/A".to_string(),
    }
}

fn format_opt_u64(v: Option<u64>) -> String {
    v.map(|n| n.to_string())
        .unwrap_or_else(|| "N/A".to_string())
}

fn render_group_table(
    out: &mut String,
    heading: &str,
    col_header: &str,
    groups: &[UsageGroupJson],
) {
    let _ = writeln!(out, "\n### {heading}\n");
    if groups.is_empty() {
        let _ = writeln!(out, "(nenhum dado)");
        return;
    }
    let _ = writeln!(
        out,
        "| {col_header} | Execuções | Turnos | Tokens (In / Out / Cache) | % Cache Hit | Custo | Duração |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|---|");
    for group in groups {
        let t = &group.totals;
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} / {} / {} | {} | {} | {} |",
            escape_table_cell(&group.key),
            t.executions,
            format_total(t.turns, t.turns_partial),
            format_total(t.input_tokens, t.input_tokens_partial),
            format_total(t.output_tokens, t.output_tokens_partial),
            format_total(t.cache_read_tokens, t.cache_read_tokens_partial),
            format_cache_hit_pct(t.cache_hit_pct),
            format_cost_total(t.cost_usd, t.cost_usd_partial),
            format_duration_ms(t.duration_ms),
        );
    }
}

/// Renders the dedicated token usage report in Markdown, sanitizing and redacting all text fields.
pub fn render_usage_markdown(state: &RunState, extra_secrets: &[&str]) -> String {
    let report = build_usage_json(state, extra_secrets);
    let s = &report.summary;
    let mut out = String::new();

    let _ = writeln!(out, "# Relatório de Consumo — {}\n", s.workflow);
    let _ = writeln!(out, "## Resumo da Run\n");
    let _ = writeln!(out, "- **Run ID:** `{}`", s.run_id);
    let _ = writeln!(out, "- **Workflow:** `{}`", s.workflow);
    let _ = writeln!(out, "- **Status:** {}", s.status);
    let _ = writeln!(out, "- **Ciclos:** {}/{}", s.current_cycle, s.max_cycles);
    let _ = writeln!(out, "- **Gate retries usados:** {}", s.gate_retries_used);
    let _ = writeln!(
        out,
        "- **Trocas de modelo:** {} escalate, {} fallback",
        s.escalate_count, s.fallback_count
    );
    let _ = writeln!(
        out,
        "- **Duração total:** {}",
        format_duration_ms(s.total_duration_ms)
    );

    if !s.model_switches.is_empty() {
        let _ = writeln!(out, "\n### Detalhes das trocas de modelo\n");
        for sw in &s.model_switches {
            let mut details = Vec::new();
            if let Some(from_cycle) = sw.escalated_from_cycle {
                details.push(format!("escalate a partir do ciclo {from_cycle}"));
            }
            if let Some(prev) = sw.fallback_from.as_deref() {
                details.push(format!("fallback de `{prev}`"));
            }
            let _ = writeln!(
                out,
                "- Ciclo {} · `{}` → `{}` ({}; resultado: {})",
                sw.cycle,
                sw.stage_id,
                sw.target_model,
                details.join(", "),
                sw.outcome
            );
        }
    }

    let _ = writeln!(out, "\n## Execuções (passo a passo)\n");
    if report.executions.is_empty() {
        let _ = writeln!(out, "(nenhuma etapa executada)");
    } else {
        let _ = writeln!(
            out,
            "| Ciclo | Estágio | Role | Provider:Modelo | Turnos | Tokens (In / Out / Cache) | % Cache Hit | Custo | Duração | Resultado |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|---|");
        for exec in &report.executions {
            let cost = exec
                .cost_usd
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "N/A".to_string());
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} / {} / {} | {} | {} | {} | {} |",
                escape_table_cell(&exec.cycle_label),
                escape_table_cell(&exec.stage_id),
                escape_table_cell(&exec.role),
                escape_table_cell(&exec.provider_model),
                format_opt_u64(exec.turns),
                format_opt_u64(exec.input_tokens),
                format_opt_u64(exec.output_tokens),
                format_opt_u64(exec.cache_read_tokens),
                format_cache_hit_pct(exec.cache_hit_pct),
                cost,
                format_duration_ms(exec.duration_ms),
                escape_table_cell(&exec.result_label),
            );
        }
    }

    let t = &report.totals;
    let _ = writeln!(out, "\n## Totais Agregados\n");
    let _ = writeln!(out, "### Geral\n");
    let _ = writeln!(out, "- **Execuções:** {}", t.executions);
    let _ = writeln!(
        out,
        "- **Turnos:** {}",
        format_total(t.turns, t.turns_partial)
    );
    let _ = writeln!(
        out,
        "- **Tokens de entrada:** {}",
        format_total(t.input_tokens, t.input_tokens_partial)
    );
    let _ = writeln!(
        out,
        "- **Tokens de saída:** {}",
        format_total(t.output_tokens, t.output_tokens_partial)
    );
    let _ = writeln!(
        out,
        "- **Tokens de cache (leitura):** {}",
        format_total(t.cache_read_tokens, t.cache_read_tokens_partial)
    );
    let _ = writeln!(
        out,
        "- **% Cache Hit:** {}",
        format_cache_hit_pct(t.cache_hit_pct)
    );
    let _ = writeln!(
        out,
        "- **Custo estimado:** {}",
        format_cost_total(t.cost_usd, t.cost_usd_partial)
    );
    let _ = writeln!(
        out,
        "- **Duração total:** {}",
        format_duration_ms(t.duration_ms)
    );

    render_group_table(&mut out, "Por `role`", "Role", &report.by_role);
    render_group_table(
        &mut out,
        "Por `provider:model`",
        "Provider:Modelo",
        &report.by_provider_model,
    );

    out
}

fn validate_run_id(run_id: &str) -> Result<()> {
    if run_id.is_empty()
        || run_id == "."
        || run_id.contains("..")
        || run_id.contains('/')
        || run_id.contains('\\')
        || run_id.contains('\0')
    {
        bail!("run_id inválido para relatório de uso: '{run_id}'");
    }
    Ok(())
}

fn ensure_usage_dir_nofollow(usage_dir: &Path) -> Result<OwnedFd> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = usage_dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("'{}' é um link simbólico e foi recusado", cur.display());
                }
                if !meta.file_type().is_dir() {
                    bail!("'{}' já existe e não é um diretório", cur.display());
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(file_name) = cur.file_name().map(PathBuf::from) else {
                    bail!("caminho inválido para usage_dir: {}", usage_dir.display());
                };
                missing.push(file_name);
                let Some(parent) = cur.parent() else {
                    bail!("caminho inválido para usage_dir: {}", usage_dir.display());
                };
                if parent.as_os_str().is_empty() {
                    break;
                }
                cur = parent.to_path_buf();
            }
            Err(err) => {
                return Err(err).with_context(|| format!("falha ao verificar {}", cur.display()));
            }
        }
    }

    for seg in missing.into_iter().rev() {
        cur.push(seg);
        match fs::create_dir(&cur) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&cur)
                    .with_context(|| format!("falha ao verificar {}", cur.display()))?;
                if meta.file_type().is_symlink() {
                    bail!("'{}' é um link simbólico e foi recusado", cur.display());
                }
                if !meta.file_type().is_dir() {
                    bail!("'{}' já existe e não é um diretório", cur.display());
                }
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("falha ao criar diretório {}", cur.display()));
            }
        }
    }

    let raw_dir = usage_dir
        .to_str()
        .with_context(|| format!("caminho não UTF-8 para usage_dir: {}", usage_dir.display()))?;
    let c_dir = CString::new(raw_dir).with_context(|| {
        format!(
            "caminho inválido (NUL) para usage_dir: {}",
            usage_dir.display()
        )
    })?;
    // SAFETY: c_dir is NUL-terminated; O_DIRECTORY | O_NOFOLLOW refuses symlinks and non-directories.
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!(
                "'{}' é um link simbólico e foi recusado",
                usage_dir.display()
            );
        }
        return Err(err).with_context(|| format!("falha ao abrir {}", usage_dir.display()));
    }
    // SAFETY: fd is a newly opened descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn write_file_nofollow(dir_fd: BorrowedFd<'_>, filename: &str, bytes: &[u8]) -> Result<()> {
    let c_name =
        CString::new(filename).with_context(|| format!("nome de arquivo inválido: {filename}"))?;
    // SAFETY: dir_fd is an open directory fd, c_name is NUL-terminated, O_NOFOLLOW refuses symlinks.
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            bail!("arquivo '{filename}' é um link simbólico e foi recusado");
        }
        return Err(err).with_context(|| format!("falha ao abrir '{filename}'"));
    }
    // SAFETY: fd is a newly opened descriptor owned by us.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: owned_fd is a valid open file descriptor.
    if unsafe { libc::fstat(owned_fd.as_raw_fd(), &mut st) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("falha ao inspecionar '{filename}'"));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        bail!("arquivo '{filename}' não é um arquivo regular");
    }
    let mut file = File::from(owned_fd);
    file.write_all(bytes)
        .with_context(|| format!("falha ao gravar '{filename}'"))?;
    file.sync_all()
        .with_context(|| format!("falha ao sincronizar '{filename}'"))?;
    Ok(())
}

/// Writes `<run_id>.md` and `<run_id>.json` inside `usage_dir`, creating `usage_dir` if absent
/// and refusing symlinks on both the directory and the target files.
pub fn write_usage_report(
    usage_dir: &Path,
    state: &RunState,
    extra_secrets: &[&str],
) -> Result<()> {
    validate_run_id(&state.run_id)?;
    let dir_fd = ensure_usage_dir_nofollow(usage_dir)?;

    let md = render_usage_markdown(state, extra_secrets);
    let json_report = build_usage_json(state, extra_secrets);
    let json_bytes =
        serde_json::to_vec_pretty(&json_report).context("falha ao serializar usage report JSON")?;

    let md_name = format!("{}.md", state.run_id);
    let json_name = format!("{}.json", state.run_id);

    write_file_nofollow(
        unsafe { BorrowedFd::borrow_raw(dir_fd.as_raw_fd()) },
        &md_name,
        md.as_bytes(),
    )?;
    write_file_nofollow(
        unsafe { BorrowedFd::borrow_raw(dir_fd.as_raw_fd()) },
        &json_name,
        &json_bytes,
    )?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatsGroupBy {
    Workflow,
    Provider,
    Model,
    FailureKind,
    Project,
    Campaign,
}

impl StatsGroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::Provider => "provider",
            Self::Model => "model",
            Self::FailureKind => "failure_kind",
            Self::Project => "project",
            Self::Campaign => "campaign",
        }
    }

    fn column_header(self) -> &'static str {
        match self {
            Self::Workflow => "Workflow",
            Self::Provider => "Provider",
            Self::Model => "Model",
            Self::FailureKind => "Failure kind",
            Self::Project => "Project",
            Self::Campaign => "Campaign",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StallBreakdown {
    pub stall: usize,
    pub tool_stall: usize,
    pub zero_output: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsRow {
    pub key: String,
    pub runs: usize,
    pub pass_runs: usize,
    pub executions: usize,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
    pub cost_usd: f64,
    pub duration_ms: u64,
    pub gate_retries: usize,
    pub escalates: usize,
    pub fallbacks: usize,
    pub stalls: StallBreakdown,
    #[serde(default)]
    pub command_stage_reruns: u64,
    #[serde(default)]
    pub cache_hits: u64,
    #[serde(default)]
    pub cache_misses: u64,
    #[serde(default)]
    pub cold_builds: u64,
    #[serde(default)]
    pub cycle_retries: u64,
    #[serde(default)]
    pub resume_chain_depth: u64,
}

impl StatsRow {
    fn empty(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            runs: 0,
            pass_runs: 0,
            executions: 0,
            turns: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_hit_pct: None,
            cost_usd: 0.0,
            duration_ms: 0,
            gate_retries: 0,
            escalates: 0,
            fallbacks: 0,
            stalls: StallBreakdown::default(),
            command_stage_reruns: 0,
            cache_hits: 0,
            cache_misses: 0,
            cold_builds: 0,
            cycle_retries: 0,
            resume_chain_depth: 0,
        }
    }

    fn record_rework(&mut self, rework: &ReworkMetrics) {
        self.command_stage_reruns = self
            .command_stage_reruns
            .saturating_add(rework.command_stage_reruns);
        self.cache_hits = self.cache_hits.saturating_add(rework.cache_hits);
        self.cache_misses = self.cache_misses.saturating_add(rework.cache_misses);
        self.cold_builds = self.cold_builds.saturating_add(rework.cold_builds);
        self.cycle_retries = self.cycle_retries.saturating_add(rework.cycle_retries);
        self.resume_chain_depth = self
            .resume_chain_depth
            .saturating_add(rework.resume_chain_depth);
    }

    fn record_execution(&mut self, exec: &UsageExecutionJson) {
        self.executions += 1;
        self.turns = self.turns.saturating_add(exec.turns.unwrap_or(0));
        self.input_tokens = self
            .input_tokens
            .saturating_add(exec.input_tokens.unwrap_or(0));
        self.output_tokens = self
            .output_tokens
            .saturating_add(exec.output_tokens.unwrap_or(0));
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(exec.cache_read_tokens.unwrap_or(0));
        if let Some(cost) = exec.cost_usd.filter(|c| c.is_finite()) {
            self.cost_usd += cost;
        }
        self.duration_ms = self.duration_ms.saturating_add(exec.duration_ms);
        if exec.gate_retry.is_some() {
            self.gate_retries += 1;
        }
        if exec.escalated_from_cycle.is_some() {
            self.escalates += 1;
        }
        if exec.fallback_from.is_some() {
            self.fallbacks += 1;
        }
        match exec.stop_kind.as_deref() {
            Some("stall") => self.stalls.stall += 1,
            Some("tool_stall") => self.stalls.tool_stall += 1,
            Some("zero_output") => self.stalls.zero_output += 1,
            _ => {}
        }
    }

    fn finalize(&mut self) {
        self.cache_hit_pct = compute_cache_hit_pct(self.input_tokens, self.cache_read_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopStats {
    pub group_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub total_runs: usize,
    pub skipped_files: usize,
    pub pass_runs: usize,
    pub escalate_runs: usize,
    pub error_runs: usize,
    pub cancelled_runs: usize,
    pub totals: StatsRow,
    pub rows: Vec<StatsRow>,
}

/// Parses a `--since` filter (`YYYY-MM-DD` at 00:00:00 UTC or RFC3339) into epoch milliseconds.
pub fn parse_since_ms(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("data vazia para --since (use YYYY-MM-DD ou RFC3339)");
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = date.and_hms_opt(0, 0, 0) {
            return Ok(ndt.and_utc().timestamp_millis());
        }
    }
    bail!("data inválida para --since: '{raw}' (use YYYY-MM-DD ou RFC3339)")
}

/// Parses an `--until` filter. A bare date means the very end of that UTC day,
/// so `--since X --until X` includes the whole day.
pub fn parse_until_ms(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("data vazia para --until (use YYYY-MM-DD ou RFC3339)");
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = date.and_hms_milli_opt(23, 59, 59, 999) {
            return Ok(ndt.and_utc().timestamp_millis());
        }
    }
    bail!("data inválida para --until: '{raw}' (use YYYY-MM-DD ou RFC3339)")
}

fn parse_run_id_timestamp_ms(run_id: &str) -> Option<i64> {
    let bytes = run_id.as_bytes();
    let mut i = 0usize;
    while i <= bytes.len() {
        if i == 0 || bytes[i - 1] == b'-' {
            let rest = &run_id[i..];
            if rest.len() >= 15 && (rest.len() == 15 || rest.as_bytes()[15] == b'-') {
                let cand = &rest[..15];
                let cb = cand.as_bytes();
                if cb[8] == b'-'
                    && cb[..8].iter().all(u8::is_ascii_digit)
                    && cb[9..].iter().all(u8::is_ascii_digit)
                {
                    if let Ok(ndt) = NaiveDateTime::parse_from_str(cand, "%Y%m%d-%H%M%S") {
                        return Some(ndt.and_utc().timestamp_millis());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Returns the run start timestamp in epoch milliseconds, falling back to `run_id` UTC prefix.
pub fn run_started_at_ms(report: &UsageReportJson) -> Option<i64> {
    report
        .summary
        .started_at_ms
        .or_else(|| parse_run_id_timestamp_ms(&report.summary.run_id))
}

/// Loads regular non-symlink `*.json` usage reports from `usage_dir`, returning `(reports, skipped_count)`.
pub fn load_usage_reports(usage_dir: &Path) -> Result<(Vec<UsageReportJson>, usize)> {
    match fs::symlink_metadata(usage_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "'{}' é um link simbólico e foi recusado",
                    usage_dir.display()
                );
            }
            if !meta.file_type().is_dir() {
                bail!("'{}' não é um diretório", usage_dir.display());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), 0));
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("falha ao inspecionar {}", usage_dir.display()));
        }
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(usage_dir)
        .with_context(|| format!("falha ao listar {}", usage_dir.display()))?
    {
        let entry =
            entry.with_context(|| format!("falha ao ler entrada em {}", usage_dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    paths.sort();

    let mut reports = Vec::new();
    let mut skipped = 0usize;
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            skipped += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            skipped += 1;
            continue;
        };
        match serde_json::from_slice::<UsageReportJson>(&bytes) {
            Ok(report) => reports.push(report),
            Err(_) => skipped += 1,
        }
    }

    Ok((reports, skipped))
}

/// Filters applied to a set of runs before aggregation. Every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsFilter {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub project: Option<String>,
    pub campaign: Option<String>,
    pub workflow: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub failure_kind: Option<String>,
}

/// One run in the stats dataset, regardless of whether it came from `orch.db` or
/// a legacy `.loops/loop-usage/*.json` report.
#[derive(Debug, Clone, PartialEq)]
pub struct StatsRun {
    pub run_id: String,
    pub workflow: String,
    pub project: String,
    pub campaign: String,
    pub status: String,
    pub failure_kind: Option<String>,
    pub started_at_ms: Option<i64>,
    /// Wall-clock duration of the run, used by the cost-benefit report.
    pub duration_ms: u64,
    /// Cycles consumed by the run, used by the cost-benefit report.
    pub cycles: u32,
    pub rework: ReworkMetrics,
    pub executions: Vec<UsageExecutionJson>,
}

fn stats_run_from_report(report: &UsageReportJson) -> StatsRun {
    StatsRun {
        run_id: report.summary.run_id.clone(),
        workflow: report.summary.workflow.clone(),
        project: String::new(),
        campaign: String::new(),
        status: report.summary.status.clone(),
        failure_kind: None,
        started_at_ms: run_started_at_ms(report),
        duration_ms: report.summary.total_duration_ms,
        cycles: report.summary.current_cycle,
        rework: ReworkMetrics::default(),
        executions: report.executions.clone(),
    }
}

fn provider_model(provider: Option<&str>, model: Option<&str>) -> String {
    match (
        provider.filter(|p| !p.trim().is_empty()),
        model.filter(|m| !m.trim().is_empty()),
    ) {
        (Some(p), Some(m)) => format!("{p}:{m}"),
        (Some(p), None) => p.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => "command".to_string(),
    }
}

fn usage_execution_from_stage(exec: &LoopStageExecutionRecord) -> UsageExecutionJson {
    let provider_model = provider_model(exec.provider.as_deref(), exec.model.as_deref());
    let input_tokens = exec.input_tokens;
    let cache_read_tokens = exec.cache_read_tokens;
    UsageExecutionJson {
        cycle: exec.cycle,
        gate_retry: exec.gate_retry,
        cycle_label: format_cycle_label(exec.cycle, exec.gate_retry),
        stage_id: exec.stage_id.clone(),
        role: exec.role.clone(),
        provider_model,
        turns: exec.turns,
        input_tokens,
        output_tokens: exec.output_tokens,
        cache_read_tokens,
        cache_hit_pct: compute_cache_hit_pct(
            input_tokens.unwrap_or(0),
            cache_read_tokens.unwrap_or(0),
        ),
        cost_usd: exec.cost_usd,
        duration_ms: exec.duration_ms,
        outcome: exec.outcome.clone(),
        verdict: exec.verdict.clone(),
        fallback_from: exec.fallback_from.clone(),
        escalated_from_cycle: exec.escalated_from_cycle,
        stop_kind: exec.stop_kind.clone(),
        failure_kind: exec.failure_kind.clone(),
        result_label: build_result_label(
            &exec.outcome,
            exec.verdict.as_deref(),
            exec.escalated_from_cycle,
            exec.fallback_from.as_deref(),
        ),
    }
}

fn stats_run_from_history(
    history: &LoopRunHistoryRecord,
    executions: &[LoopStageExecutionRecord],
) -> StatsRun {
    StatsRun {
        run_id: history.run_id.clone(),
        workflow: history.workflow.clone(),
        project: history.project_root.clone().unwrap_or_default(),
        campaign: history.campaign_id.clone().unwrap_or_default(),
        status: history.status.clone(),
        failure_kind: history.failure_kind.clone(),
        started_at_ms: history
            .started_at_ms
            .or(history.finished_at_ms)
            .or_else(|| parse_run_id_timestamp_ms(&history.run_id)),
        duration_ms: history.duration_ms,
        cycles: history.current_cycle,
        rework: history
            .rework_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default(),
        executions: executions.iter().map(usage_execution_from_stage).collect(),
    }
}

/// A row migrated from `loop_runs` has no durable history yet: no structured
/// timestamps/summary and no stage executions. Such a row must not block the
/// best-effort import of a legacy `.loops/loop-usage/<run_id>.json` report.
fn history_is_migration_placeholder(history: &LoopRunHistoryRecord) -> bool {
    history.started_at_ms.is_none() && history.finished_at_ms.is_none() && history.summary.is_none()
}

/// Reads structured run history and stage executions directly from `orch.db`.
pub fn load_stats_runs_from_store(store: &OrchStore) -> Result<Vec<StatsRun>> {
    let histories = store.list_loop_run_histories()?;
    let mut runs = Vec::with_capacity(histories.len());
    for history in histories {
        // Usage reports are only written once a run is final; keep that contract.
        if history.status == "RUNNING" {
            continue;
        }
        let executions = store.list_loop_stage_executions(&history.run_id)?;
        runs.push(stats_run_from_history(&history, &executions));
    }
    Ok(runs)
}

/// Loads the DB-backed runs and best-effort imports legacy usage reports whose
/// `run_id` is not present in the DB yet. A run present in the DB only as a
/// migration placeholder (no durable timestamps/summary and no executions) is
/// replaced by its legacy report when available. Returns
/// `(runs, skipped_legacy_files)`. Passing `None` as `usage_dir` skips the
/// legacy import entirely, which keeps `loop stats` usable outside a git repo.
pub fn load_stats_runs(
    store: &OrchStore,
    usage_dir: Option<&Path>,
) -> Result<(Vec<StatsRun>, usize)> {
    let histories = store.list_loop_run_histories()?;
    let mut runs: Vec<StatsRun> = Vec::with_capacity(histories.len());
    let mut placeholders: BTreeSet<String> = BTreeSet::new();
    for history in &histories {
        // Usage reports are only written once a run is final; keep that contract.
        if history.status == "RUNNING" {
            continue;
        }
        let executions = store.list_loop_stage_executions(&history.run_id)?;
        if history_is_migration_placeholder(history) && executions.is_empty() {
            placeholders.insert(history.run_id.clone());
        }
        runs.push(stats_run_from_history(history, &executions));
    }
    let Some(usage_dir) = usage_dir else {
        return Ok((runs, 0));
    };
    let (reports, skipped) = load_usage_reports(usage_dir)?;
    let mut index_by_id: BTreeMap<String, usize> = runs
        .iter()
        .enumerate()
        .map(|(idx, run)| (run.run_id.clone(), idx))
        .collect();
    for report in reports {
        let run_id = report.summary.run_id.clone();
        if let Some(&idx) = index_by_id.get(&run_id) {
            if placeholders.remove(&run_id) {
                let mut imported = stats_run_from_report(&report);
                // Keep durable dimensions already known from `loop_runs`.
                if imported.project.is_empty() {
                    imported.project = runs[idx].project.clone();
                }
                if imported.campaign.is_empty() {
                    imported.campaign = runs[idx].campaign.clone();
                }
                if imported.failure_kind.is_none() {
                    imported.failure_kind = runs[idx].failure_kind.clone();
                }
                if imported.started_at_ms.is_none() {
                    imported.started_at_ms = runs[idx].started_at_ms;
                }
                runs[idx] = imported;
            }
        } else {
            runs.push(stats_run_from_report(&report));
            index_by_id.insert(run_id, runs.len() - 1);
        }
    }
    Ok((runs, skipped))
}

fn matches_ci(filter: &Option<String>, value: &str) -> bool {
    filter
        .as_deref()
        .is_none_or(|f| f.eq_ignore_ascii_case(value))
}

fn matches_optional_ci(filter: &Option<String>, value: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(f) => value.is_some_and(|v| v.eq_ignore_ascii_case(f)),
    }
}

fn dimension_value(raw: &str) -> &str {
    if raw.trim().is_empty() {
        "-"
    } else {
        raw
    }
}

fn matches_project(filter: &Option<String>, project: &str) -> bool {
    let Some(wanted) = filter.as_deref() else {
        return true;
    };
    let value = dimension_value(project);
    if wanted.eq_ignore_ascii_case(value) {
        return true;
    }
    std::path::Path::new(value)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
}

fn execution_matches_model(exec: &UsageExecutionJson, wanted: &str) -> bool {
    let pm = exec.provider_model.as_str();
    if pm.eq_ignore_ascii_case(wanted) {
        return true;
    }
    pm.split_once(':')
        .is_some_and(|(_, model)| model.eq_ignore_ascii_case(wanted))
}

fn execution_group_key(exec: &UsageExecutionJson, by: StatsGroupBy) -> String {
    let pm = exec.provider_model.as_str();
    match by {
        StatsGroupBy::Workflow
        | StatsGroupBy::FailureKind
        | StatsGroupBy::Project
        | StatsGroupBy::Campaign => unreachable!("run grouping uses StatsRun fields"),
        StatsGroupBy::Provider => {
            if pm == "command" {
                "command".to_string()
            } else if let Some((prov, _)) = pm.split_once(':') {
                prov.to_string()
            } else {
                pm.to_string()
            }
        }
        StatsGroupBy::Model => {
            if pm == "command" {
                "command".to_string()
            } else if let Some((_, model)) = pm.split_once(':') {
                model.to_string()
            } else {
                pm.to_string()
            }
        }
    }
}

fn run_group_key(run: &StatsRun, by: StatsGroupBy) -> String {
    match by {
        StatsGroupBy::Workflow => dimension_value(&run.workflow).to_string(),
        StatsGroupBy::FailureKind => run
            .failure_kind
            .as_deref()
            .map(dimension_value)
            .unwrap_or("-")
            .to_string(),
        StatsGroupBy::Project => dimension_value(&run.project).to_string(),
        StatsGroupBy::Campaign => dimension_value(&run.campaign).to_string(),
        StatsGroupBy::Provider | StatsGroupBy::Model => {
            unreachable!("execution grouping uses execution_group_key")
        }
    }
}

/// Aggregates runs into `LoopStats` after applying `filter` and grouping by `by`.
pub fn compute_loop_stats_with_filter(
    runs: &[StatsRun],
    filter: &StatsFilter,
    since_label: Option<&str>,
    by: StatsGroupBy,
) -> LoopStats {
    let mut total_runs = 0usize;
    let mut pass_runs = 0usize;
    let mut escalate_runs = 0usize;
    let mut error_runs = 0usize;
    let mut cancelled_runs = 0usize;
    let mut totals = StatsRow::empty("TOTAL");
    let mut rows_map: BTreeMap<String, StatsRow> = BTreeMap::new();

    for run in runs {
        if let Some(cutoff) = filter.since_ms {
            if !run.started_at_ms.is_some_and(|ts| ts >= cutoff) {
                continue;
            }
        }
        if let Some(cutoff) = filter.until_ms {
            if !run.started_at_ms.is_some_and(|ts| ts <= cutoff) {
                continue;
            }
        }
        if !matches_ci(&filter.workflow, &run.workflow)
            || !matches_ci(&filter.status, &run.status)
            || !matches_optional_ci(&filter.failure_kind, run.failure_kind.as_deref())
            || !matches_project(&filter.project, &run.project)
            || !matches_ci(&filter.campaign, dimension_value(&run.campaign))
        {
            continue;
        }

        let executions: Vec<&UsageExecutionJson> = if let Some(model) = filter.model.as_deref() {
            let filtered: Vec<&UsageExecutionJson> = run
                .executions
                .iter()
                .filter(|exec| execution_matches_model(exec, model))
                .collect();
            if filtered.is_empty() {
                continue;
            }
            filtered
        } else {
            run.executions.iter().collect()
        };

        total_runs += 1;
        let is_pass = run.status == "PASS";
        match run.status.as_str() {
            "PASS" => pass_runs += 1,
            "ESCALATE" => escalate_runs += 1,
            "ERROR" => error_runs += 1,
            "CANCELLED" => cancelled_runs += 1,
            _ => {}
        }

        totals.record_rework(&run.rework);

        match by {
            StatsGroupBy::Workflow
            | StatsGroupBy::FailureKind
            | StatsGroupBy::Project
            | StatsGroupBy::Campaign => {
                let key = run_group_key(run, by);
                let row = rows_map
                    .entry(key.clone())
                    .or_insert_with(|| StatsRow::empty(key));
                row.runs += 1;
                if is_pass {
                    row.pass_runs += 1;
                }
                row.record_rework(&run.rework);
                for exec in &executions {
                    row.record_execution(exec);
                    totals.record_execution(exec);
                }
            }
            StatsGroupBy::Provider | StatsGroupBy::Model => {
                let mut touched: BTreeSet<String> = BTreeSet::new();
                for exec in &executions {
                    let key = execution_group_key(exec, by);
                    touched.insert(key.clone());
                    let row = rows_map
                        .entry(key.clone())
                        .or_insert_with(|| StatsRow::empty(key));
                    row.record_execution(exec);
                    totals.record_execution(exec);
                }
                for key in touched {
                    if let Some(row) = rows_map.get_mut(&key) {
                        row.runs += 1;
                        if is_pass {
                            row.pass_runs += 1;
                        }
                        row.record_rework(&run.rework);
                    }
                }
            }
        }
    }

    totals.runs = total_runs;
    totals.pass_runs = pass_runs;
    totals.finalize();

    let mut rows: Vec<StatsRow> = rows_map.into_values().collect();
    for row in &mut rows {
        row.finalize();
    }

    LoopStats {
        group_by: by.as_str().to_string(),
        since: since_label.map(str::to_string),
        total_runs,
        skipped_files: 0,
        pass_runs,
        escalate_runs,
        error_runs,
        cancelled_runs,
        totals,
        rows,
    }
}

/// Aggregates usage reports into `LoopStats` filtered by `since_ms` and grouped by `by`.
pub fn compute_loop_stats(
    reports: &[UsageReportJson],
    since_ms: Option<i64>,
    since_label: Option<&str>,
    by: StatsGroupBy,
) -> LoopStats {
    let runs: Vec<StatsRun> = reports.iter().map(stats_run_from_report).collect();
    let filter = StatsFilter {
        since_ms,
        ..StatsFilter::default()
    };
    compute_loop_stats_with_filter(&runs, &filter, since_label, by)
}

/// Renders `LoopStats` as a clean aligned CLI table with totals and stall breakdown.
pub fn render_loop_stats_table(stats: &LoopStats) -> String {
    let mut out = String::new();
    let since_part = stats
        .since
        .as_deref()
        .map(|s| format!(" desde {s}"))
        .unwrap_or_default();
    let skipped_part = if stats.skipped_files > 0 {
        format!(", {} arquivos ignorados", stats.skipped_files)
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "Loop Stats (por {}{}){} — {} runs ({} PASS, {} ESCALATE, {} ERROR, {} CANCELLED)",
        stats.group_by,
        since_part,
        skipped_part,
        stats.total_runs,
        stats.pass_runs,
        stats.escalate_runs,
        stats.error_runs,
        stats.cancelled_runs,
    );

    if stats.rows.is_empty() {
        let _ = writeln!(out, "(nenhum dado)");
        return out;
    }

    let key_header = match stats.group_by.as_str() {
        "provider" => StatsGroupBy::Provider.column_header(),
        "model" => StatsGroupBy::Model.column_header(),
        "failure_kind" => StatsGroupBy::FailureKind.column_header(),
        "project" => StatsGroupBy::Project.column_header(),
        "campaign" => StatsGroupBy::Campaign.column_header(),
        _ => StatsGroupBy::Workflow.column_header(),
    };

    let format_cells = |row: &StatsRow| -> [String; 11] {
        [
            row.key.clone(),
            format!("{}/{}", row.pass_runs, row.runs),
            row.executions.to_string(),
            row.turns.to_string(),
            format!(
                "{}/{}/{}",
                row.input_tokens, row.output_tokens, row.cache_read_tokens
            ),
            format_cache_hit_pct(row.cache_hit_pct),
            format!("${:.4}", row.cost_usd),
            format_duration_ms(row.duration_ms),
            format!("{}/{}/{}", row.gate_retries, row.escalates, row.fallbacks),
            format!(
                "{}/{}/{}",
                row.stalls.stall, row.stalls.tool_stall, row.stalls.zero_output
            ),
            format!(
                "{}/{}/{}/{}/{}/{}",
                row.command_stage_reruns,
                row.cache_hits,
                row.cache_misses,
                row.cold_builds,
                row.cycle_retries,
                row.resume_chain_depth
            ),
        ]
    };

    let headers = [
        key_header.to_string(),
        "Pass/Runs".to_string(),
        "Execs".to_string(),
        "Turnos".to_string(),
        "Tokens (In/Out/Cache)".to_string(),
        "Cache%".to_string(),
        "Custo".to_string(),
        "Duração".to_string(),
        "G/E/F".to_string(),
        "Stalls (S/T/Z)".to_string(),
        "Rework (R/H/M/C/Y/D)".to_string(),
    ];

    let mut table_rows: Vec<[String; 11]> = stats.rows.iter().map(format_cells).collect();
    let total_cells = format_cells(&stats.totals);

    let mut widths = [0usize; 11];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = widths[i].max(h.chars().count());
    }
    for r in table_rows.iter().chain(std::iter::once(&total_cells)) {
        for (i, cell) in r.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    let write_line = |out: &mut String, cols: &[String; 11]| {
        for (i, col) in cols.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let pad = widths[i].saturating_sub(col.chars().count());
            if i == 0 {
                out.push_str(col);
                for _ in 0..pad {
                    out.push(' ');
                }
            } else {
                for _ in 0..pad {
                    out.push(' ');
                }
                out.push_str(col);
            }
        }
        out.push('\n');
    };

    let sep_len: usize = widths.iter().sum::<usize>() + (widths.len() - 1) * 2;
    let sep = "-".repeat(sep_len);

    out.push('\n');
    write_line(&mut out, &headers);
    let _ = writeln!(out, "{sep}");
    for r in table_rows.drain(..) {
        write_line(&mut out, &r);
    }
    let _ = writeln!(out, "{sep}");
    write_line(&mut out, &total_cells);
    let _ = writeln!(
        out,
        "\nStalls: stall={}, tool_stall={}, zero_output={}",
        stats.totals.stalls.stall, stats.totals.stalls.tool_stall, stats.totals.stalls.zero_output,
    );
    let rework = &stats.totals;
    let _ = writeln!(
        out,
        "Rework: command_stage_reruns={}, cache_hits={}, cache_misses={}, cold_builds={}, cycle_retries={}, resume_chain_depth={}",
        rework.command_stage_reruns,
        rework.cache_hits,
        rework.cache_misses,
        rework.cold_builds,
        rework.cycle_retries,
        rework.resume_chain_depth,
    );

    out
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn csv_row(fields: &[String]) -> String {
    let mut line = fields
        .iter()
        .map(|f| csv_field(f))
        .collect::<Vec<_>>()
        .join(",");
    line.push('\n');
    line
}

/// Renders `LoopStats` as CSV (header, one row per group, then TOTAL).
pub fn render_loop_stats_csv(stats: &LoopStats) -> String {
    let mut out = String::new();
    out.push_str(
        "group_by,key,runs,pass_runs,executions,turns,input_tokens,output_tokens,\
         cache_read_tokens,cache_hit_pct,cost_usd,duration_ms,gate_retries,escalates,\
         fallbacks,stalls_stall,stalls_tool_stall,stalls_zero_output,command_stage_reruns,\
         cache_hits,cache_misses,cold_builds,cycle_retries,resume_chain_depth\n",
    );
    let render = |row: &StatsRow, out: &mut String| {
        let cache = row
            .cache_hit_pct
            .filter(|v| v.is_finite())
            .map(|v| format!("{v:.4}"))
            .unwrap_or_default();
        let fields = vec![
            stats.group_by.clone(),
            row.key.clone(),
            row.runs.to_string(),
            row.pass_runs.to_string(),
            row.executions.to_string(),
            row.turns.to_string(),
            row.input_tokens.to_string(),
            row.output_tokens.to_string(),
            row.cache_read_tokens.to_string(),
            cache,
            format!("{:.6}", row.cost_usd),
            row.duration_ms.to_string(),
            row.gate_retries.to_string(),
            row.escalates.to_string(),
            row.fallbacks.to_string(),
            row.stalls.stall.to_string(),
            row.stalls.tool_stall.to_string(),
            row.stalls.zero_output.to_string(),
            row.command_stage_reruns.to_string(),
            row.cache_hits.to_string(),
            row.cache_misses.to_string(),
            row.cold_builds.to_string(),
            row.cycle_retries.to_string(),
            row.resume_chain_depth.to_string(),
        ];
        out.push_str(&csv_row(&fields));
    };
    for row in &stats.rows {
        render(row, &mut out);
    }
    render(&stats.totals, &mut out);
    out
}

/// One group in the cost-benefit report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostBenefitRow {
    pub key: String,
    pub runs: usize,
    pub pass_runs: usize,
    pub pass_rate: f64,
    pub median_duration_ms: u64,
    pub avg_cycles: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_cost_per_pass_usd: Option<f64>,
    pub failure_kinds: BTreeMap<String, usize>,
}

/// Cost-benefit aggregate over runs from `orch.db`/legacy usage reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostBenefitReport {
    pub group_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub total_runs: usize,
    pub pass_runs: usize,
    pub pass_rate: f64,
    pub median_duration_ms: u64,
    pub avg_cycles: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_cost_per_pass_usd: Option<f64>,
    pub failure_kinds: BTreeMap<String, usize>,
    pub rows: Vec<CostBenefitRow>,
}

#[derive(Default)]
struct CostBenefitAcc {
    runs: usize,
    pass_runs: usize,
    durations: Vec<u64>,
    cycles_total: u64,
    cost_usd: f64,
    cost_seen: bool,
    failure_kinds: BTreeMap<String, usize>,
}

impl CostBenefitAcc {
    fn add_run(&mut self, pass: bool, duration_ms: u64, cycles: u32) {
        self.runs += 1;
        if pass {
            self.pass_runs += 1;
        }
        self.durations.push(duration_ms);
        self.cycles_total = self.cycles_total.saturating_add(u64::from(cycles));
    }

    fn add_cost(&mut self, cost: Option<f64>) {
        if let Some(cost) = cost.filter(|c| c.is_finite()) {
            self.cost_usd += cost;
            self.cost_seen = true;
        }
    }

    fn add_failure(&mut self, kind: Option<&str>) {
        if let Some(kind) = kind.filter(|k| !k.trim().is_empty()) {
            *self.failure_kinds.entry(kind.to_string()).or_default() += 1;
        }
    }

    fn finish(self, key: String) -> CostBenefitRow {
        let mut durations = self.durations;
        durations.sort_unstable();
        let median_duration_ms = if durations.is_empty() {
            0
        } else {
            let mid = durations.len() / 2;
            if durations.len().is_multiple_of(2) {
                durations[mid - 1].saturating_add(durations[mid]) / 2
            } else {
                durations[mid]
            }
        };
        let pass_rate = if self.runs == 0 {
            0.0
        } else {
            self.pass_runs as f64 / self.runs as f64
        };
        let avg_cycles = if self.runs == 0 {
            0.0
        } else {
            self.cycles_total as f64 / self.runs as f64
        };
        let avg_cost_per_pass_usd = if self.pass_runs == 0 || !self.cost_seen {
            None
        } else {
            Some(self.cost_usd / self.pass_runs as f64)
        };
        CostBenefitRow {
            key,
            runs: self.runs,
            pass_runs: self.pass_runs,
            pass_rate,
            median_duration_ms,
            avg_cycles,
            avg_cost_per_pass_usd,
            failure_kinds: self.failure_kinds,
        }
    }
}

fn exec_failure_label(exec: &UsageExecutionJson) -> Option<&str> {
    exec.failure_kind
        .as_deref()
        .or(match exec.outcome.as_str() {
            "OK" | "PASS" | "RUNNING" => None,
            "CANCELLED" => Some("cancelled"),
            "STALLED" => Some("stalled"),
            "SCOPE_VIOLATION" => Some("scope_violation"),
            "RETRY" | "MALFORMED_VERDICT" => Some("review_rejected"),
            "TIMEOUT" | "MAX_DURATION" => Some("model_timeout"),
            _ => Some("gate_failed"),
        })
}

/// Aggregates pass rate, median duration, average cycles, average cost per PASS and failure-kind
/// counts. Data comes from the same filtered run set as `loop stats`.
pub fn compute_cost_benefit(
    runs: &[StatsRun],
    filter: &StatsFilter,
    since_label: Option<&str>,
    by: StatsGroupBy,
) -> CostBenefitReport {
    let mut rows_map: BTreeMap<String, CostBenefitAcc> = BTreeMap::new();
    let mut totals = CostBenefitAcc::default();

    for run in runs {
        if let Some(cutoff) = filter.since_ms {
            if !run.started_at_ms.is_some_and(|ts| ts >= cutoff) {
                continue;
            }
        }
        if let Some(cutoff) = filter.until_ms {
            if !run.started_at_ms.is_some_and(|ts| ts <= cutoff) {
                continue;
            }
        }
        if !matches_ci(&filter.workflow, &run.workflow)
            || !matches_ci(&filter.status, &run.status)
            || !matches_optional_ci(&filter.failure_kind, run.failure_kind.as_deref())
            || !matches_project(&filter.project, &run.project)
            || !matches_ci(&filter.campaign, dimension_value(&run.campaign))
        {
            continue;
        }
        let executions: Vec<&UsageExecutionJson> = if let Some(model) = filter.model.as_deref() {
            let filtered: Vec<&UsageExecutionJson> = run
                .executions
                .iter()
                .filter(|exec| execution_matches_model(exec, model))
                .collect();
            if filtered.is_empty() {
                continue;
            }
            filtered
        } else {
            run.executions.iter().collect()
        };
        let is_pass = run.status == "PASS";
        totals.add_run(is_pass, run.duration_ms, run.cycles);
        totals.add_failure(run.failure_kind.as_deref());
        for exec in &executions {
            totals.add_cost(exec.cost_usd);
        }

        match by {
            StatsGroupBy::Workflow
            | StatsGroupBy::FailureKind
            | StatsGroupBy::Project
            | StatsGroupBy::Campaign => {
                let key = run_group_key(run, by);
                let row = rows_map.entry(key.clone()).or_default();
                row.add_run(is_pass, run.duration_ms, run.cycles);
                row.add_failure(run.failure_kind.as_deref());
                for exec in &executions {
                    row.add_cost(exec.cost_usd);
                }
            }
            StatsGroupBy::Provider | StatsGroupBy::Model => {
                let mut per_run: BTreeMap<String, (u64, f64, bool)> = BTreeMap::new();
                for exec in &executions {
                    let key = execution_group_key(exec, by);
                    let entry = per_run.entry(key).or_insert((0, 0.0, false));
                    entry.0 = entry.0.saturating_add(exec.duration_ms);
                    if let Some(cost) = exec.cost_usd.filter(|c| c.is_finite()) {
                        entry.1 += cost;
                        entry.2 = true;
                    }
                    let failure = exec_failure_label(exec).map(str::to_string);
                    let row = rows_map.entry(execution_group_key(exec, by)).or_default();
                    row.add_failure(failure.as_deref());
                }
                for (key, (_duration, cost, cost_seen)) in per_run {
                    let row = rows_map.entry(key.clone()).or_default();
                    row.add_run(is_pass, run.duration_ms, run.cycles);
                    if cost_seen {
                        row.add_cost(Some(cost));
                    }
                }
            }
        }
    }

    let mut rows: Vec<CostBenefitRow> = rows_map
        .into_iter()
        .map(|(key, acc)| acc.finish(key))
        .collect();
    rows.sort_by(|a, b| {
        b.pass_rate
            .partial_cmp(&a.pass_rate)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.cmp(&b.key))
    });
    let total = totals.finish("TOTAL".to_string());
    CostBenefitReport {
        group_by: by.as_str().to_string(),
        since: since_label.map(str::to_string),
        total_runs: total.runs,
        pass_runs: total.pass_runs,
        pass_rate: total.pass_rate,
        median_duration_ms: total.median_duration_ms,
        avg_cycles: total.avg_cycles,
        avg_cost_per_pass_usd: total.avg_cost_per_pass_usd,
        failure_kinds: total.failure_kinds,
        rows,
    }
}

fn format_pass_rate(rate: f64) -> String {
    format!("{:.1}%", rate * 100.0)
}

fn format_cost_per_pass(cost: Option<f64>) -> String {
    match cost {
        Some(cost) if cost.is_finite() => format!("${cost:.4}"),
        _ => "-".to_string(),
    }
}

fn format_failure_kinds(kinds: &BTreeMap<String, usize>) -> String {
    if kinds.is_empty() {
        return "-".to_string();
    }
    kinds
        .iter()
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Renders the cost-benefit report as a CLI table.
pub fn render_cost_benefit_table(report: &CostBenefitReport) -> String {
    let mut out = String::new();
    let since_part = report
        .since
        .as_deref()
        .map(|s| format!(" desde {s}"))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "Custo-benefício (por {}{}) — {} runs ({} PASS, {})",
        report.group_by,
        since_part,
        report.total_runs,
        report.pass_runs,
        format_pass_rate(report.pass_rate),
    );
    if report.rows.is_empty() {
        let _ = writeln!(out, "(nenhum dado)");
        return out;
    }
    let headers = [
        "Key".to_string(),
        "PASS%".to_string(),
        "Runs".to_string(),
        "Duração mediana".to_string(),
        "Ciclos médios".to_string(),
        "Custo/PASS".to_string(),
        "Falhas".to_string(),
    ];
    let format_cells = |row: &CostBenefitRow| -> [String; 7] {
        [
            row.key.clone(),
            format_pass_rate(row.pass_rate),
            row.runs.to_string(),
            format_duration_ms(row.median_duration_ms),
            format!("{:.1}", row.avg_cycles),
            format_cost_per_pass(row.avg_cost_per_pass_usd),
            format_failure_kinds(&row.failure_kinds),
        ]
    };
    let total = CostBenefitRow {
        key: "TOTAL".to_string(),
        runs: report.total_runs,
        pass_runs: report.pass_runs,
        pass_rate: report.pass_rate,
        median_duration_ms: report.median_duration_ms,
        avg_cycles: report.avg_cycles,
        avg_cost_per_pass_usd: report.avg_cost_per_pass_usd,
        failure_kinds: report.failure_kinds.clone(),
    };
    let table_rows: Vec<[String; 7]> = report.rows.iter().map(format_cells).collect();
    let total_cells = format_cells(&total);
    let mut widths = [0usize; 7];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = h.chars().count();
    }
    for row in table_rows.iter().chain(std::iter::once(&total_cells)) {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let write_line = |out: &mut String, cols: &[String; 7]| {
        for (i, col) in cols.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let pad = widths[i].saturating_sub(col.chars().count());
            if i == 0 {
                out.push_str(col);
                for _ in 0..pad {
                    out.push(' ');
                }
            } else {
                for _ in 0..pad {
                    out.push(' ');
                }
                out.push_str(col);
            }
        }
        out.push('\n');
    };
    let sep_len: usize = widths.iter().sum::<usize>() + (widths.len() - 1) * 2;
    let sep = "-".repeat(sep_len);
    out.push('\n');
    write_line(&mut out, &headers);
    let _ = writeln!(out, "{sep}");
    for row in table_rows {
        write_line(&mut out, &row);
    }
    let _ = writeln!(out, "{sep}");
    write_line(&mut out, &total_cells);
    out
}

/// Renders the cost-benefit report as CSV.
pub fn render_cost_benefit_csv(report: &CostBenefitReport) -> String {
    let mut out = String::new();
    out.push_str(
        "group_by,key,runs,pass_runs,pass_rate,median_duration_ms,avg_cycles,\
         avg_cost_per_pass_usd,failure_kinds\n",
    );
    let render = |row: &CostBenefitRow, out: &mut String| {
        let cost = row
            .avg_cost_per_pass_usd
            .filter(|v| v.is_finite())
            .map(|v| format!("{v:.6}"))
            .unwrap_or_default();
        let fields = vec![
            report.group_by.clone(),
            row.key.clone(),
            row.runs.to_string(),
            row.pass_runs.to_string(),
            format!("{:.6}", row.pass_rate),
            row.median_duration_ms.to_string(),
            format!("{:.6}", row.avg_cycles),
            cost,
            format_failure_kinds(&row.failure_kinds),
        ];
        out.push_str(&csv_row(&fields));
    };
    for row in &report.rows {
        render(row, &mut out);
    }
    let total = CostBenefitRow {
        key: "TOTAL".to_string(),
        runs: report.total_runs,
        pass_runs: report.pass_runs,
        pass_rate: report.pass_rate,
        median_duration_ms: report.median_duration_ms,
        avg_cycles: report.avg_cycles,
        avg_cost_per_pass_usd: report.avg_cost_per_pass_usd,
        failure_kinds: report.failure_kinds.clone(),
    };
    render(&total, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::{RunStatus, Usage, LOOP_STATE_SCHEMA_VERSION};
    use crate::loops::verdict::Verdict;
    use crate::loops::workflow::Provider;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn sample_state() -> RunState {
        RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261201-120000-abcd".to_string(),
            workflow: "code-review".to_string(),
            status: RunStatus::Pass,
            failure_kind: None,
            reason: None,
            sandbox: "ai-jail".to_string(),
            sandbox_exposures: Vec::new(),
            preflight: Vec::new(),
            current_cycle: 2,
            max_cycles: 3,
            branch: Some("feat/loop".to_string()),
            base_commit: Some("abc1234".to_string()),
            resumed_from: None,
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 20_000,
            last_activity_at_ms: 20_000,
            started_at_ms: 10_000,
            finished_at_ms: Some(25_000),
            executions: vec![
                Execution {
                    cycle: 1,
                    stage_id: "implement".to_string(),
                    role: "worker".to_string(),
                    provider: Some(Provider::Opencode),
                    model: Some("gpt-5.4".to_string()),
                    model_source: None,
                    command: None,
                    fallback_from: None,
                    escalated_from_cycle: None,
                    started_at_ms: 10_000,
                    finished_at_ms: Some(15_000),
                    duration_ms: 5_000,
                    usage: Usage {
                        turns: Some(4),
                        input_tokens: Some(1_000),
                        output_tokens: Some(500),
                        cache_read_tokens: Some(1_000),
                        cost_usd: Some(0.12),
                    },
                    verdict: None,
                    outcome: "OK".to_string(),
                    error: None,
                    log_file: None,
                    stop: None,
                    tool_silence: None,
                    gate_retry: None,
                    tool_extensions: None,
                    confidence: None,
                },
                Execution {
                    cycle: 1,
                    stage_id: "gate".to_string(),
                    role: "command".to_string(),
                    provider: None,
                    model: None,
                    model_source: None,
                    command: Some("cargo test".to_string()),
                    fallback_from: None,
                    escalated_from_cycle: None,
                    started_at_ms: 15_000,
                    finished_at_ms: Some(16_500),
                    duration_ms: 1_500,
                    usage: Usage::default(),
                    verdict: None,
                    outcome: "FAIL".to_string(),
                    error: Some("comando retornou código 1".to_string()),
                    log_file: None,
                    stop: None,
                    tool_silence: None,
                    gate_retry: Some(1),
                    tool_extensions: None,
                    confidence: None,
                },
                Execution {
                    cycle: 2,
                    stage_id: "review".to_string(),
                    role: "reviewer".to_string(),
                    provider: Some(Provider::Claude),
                    model: Some("claude-sonnet-4-5".to_string()),
                    model_source: None,
                    command: None,
                    fallback_from: Some("codex:gpt-5.4".to_string()),
                    escalated_from_cycle: Some(2),
                    started_at_ms: 17_000,
                    finished_at_ms: Some(25_000),
                    duration_ms: 8_000,
                    usage: Usage {
                        turns: Some(2),
                        input_tokens: Some(3_000),
                        output_tokens: Some(200),
                        cache_read_tokens: Some(1_000),
                        cost_usd: Some(0.08),
                    },
                    verdict: Some(Verdict::Pass),
                    outcome: "OK".to_string(),
                    error: None,
                    log_file: None,
                    stop: None,
                    tool_silence: None,
                    gate_retry: None,
                    tool_extensions: None,
                    confidence: None,
                },
            ],
            files: Vec::new(),
            summary: "ok".to_string(),
            active_stage: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    #[test]
    fn renders_markdown_and_builds_json_with_schema_v1() {
        let state = sample_state();
        let json = build_usage_json(&state, &[]);
        assert_eq!(json.schema_version, 1);
        assert_eq!(json.summary.run_id, "20261201-120000-abcd");
        assert_eq!(json.summary.status, "PASS");
        assert_eq!(json.summary.current_cycle, 2);
        assert_eq!(json.summary.max_cycles, 3);
        assert_eq!(json.summary.gate_retries_used, 1);
        assert_eq!(json.summary.escalate_count, 1);
        assert_eq!(json.summary.fallback_count, 1);
        assert_eq!(json.summary.total_duration_ms, 15_000);
        assert_eq!(json.executions.len(), 3);
        assert_eq!(json.executions[1].cycle_label, "c1 (g1)");
        assert_eq!(json.executions[1].provider_model, "command");

        let md = render_usage_markdown(&state, &[]);
        assert!(md.contains("# Relatório de Consumo — code-review"), "{md}");
        assert!(md.contains("- **Gate retries usados:** 1"), "{md}");
        assert!(
            md.contains("- **Trocas de modelo:** 1 escalate, 1 fallback"),
            "{md}"
        );
        assert!(md.contains("| c1 | `implement` | worker | opencode:gpt-5.4 | 4 | 1000 / 500 / 1000 | 50.0% | $0.1200 | 5.0s | OK |"), "{md}");
        assert!(md.contains("| c1 (g1) | `gate` | command | command | N/A | N/A / N/A / N/A | N/A | N/A | 1.5s | FAIL |"), "{md}");
        assert!(md.contains("| c2 | `review` | reviewer | claude:claude-sonnet-4-5 | 2 | 3000 / 200 / 1000 | 25.0% | $0.0800 | 8.0s | OK (PASS); escalate c2, fallback de codex:gpt-5.4 |"), "{md}");
    }

    #[test]
    fn cache_hit_pct_handles_normal_zero_and_missing_fields() {
        assert_eq!(compute_cache_hit_pct(1000, 1000), Some(50.0));
        assert_eq!(compute_cache_hit_pct(0, 0), None);
        assert_eq!(format_cache_hit_pct(Some(42.54)), "42.5%");
        assert_eq!(format_cache_hit_pct(None), "N/A");

        let mut state = sample_state();
        // Missing cache_read_tokens -> N/A
        state.executions[0].usage.cache_read_tokens = None;
        // Zero denominator -> N/A
        state.executions[2].usage.input_tokens = Some(0);
        state.executions[2].usage.cache_read_tokens = Some(0);

        let json = build_usage_json(&state, &[]);
        assert_eq!(json.executions[0].cache_hit_pct, None);
        assert_eq!(json.executions[2].cache_hit_pct, None);
    }

    #[test]
    fn aggregates_by_role_and_provider_model() {
        let mut state = sample_state();
        state.executions.push(Execution {
            cycle: 2,
            stage_id: "implement_2".to_string(),
            role: "worker".to_string(),
            provider: Some(Provider::Opencode),
            model: Some("gpt-5.4".to_string()),
            model_source: None,
            command: None,
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 20_000,
            finished_at_ms: Some(22_000),
            duration_ms: 2_000,
            usage: Usage {
                turns: Some(2),
                input_tokens: Some(1_000),
                output_tokens: Some(300),
                cache_read_tokens: Some(1_000),
                cost_usd: Some(0.05),
            },
            verdict: None,
            outcome: "OK".to_string(),
            error: None,
            log_file: None,
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        });

        let json = build_usage_json(&state, &[]);
        // Global totals: input = 1000 + 3000 + 1000 = 5000, cache = 1000 + 1000 + 1000 = 3000 -> 37.5%
        assert_eq!(json.totals.executions, 4);
        assert_eq!(json.totals.input_tokens, 5_000);
        assert_eq!(json.totals.cache_read_tokens, 3_000);
        assert!((json.totals.cache_hit_pct.unwrap() - 37.5).abs() < 1e-9);

        // by_role: command, reviewer, worker
        let worker_role = json.by_role.iter().find(|g| g.key == "worker").unwrap();
        assert_eq!(worker_role.totals.executions, 2);
        assert_eq!(worker_role.totals.turns, 6);
        assert_eq!(worker_role.totals.input_tokens, 2_000);
        assert_eq!(worker_role.totals.cache_read_tokens, 2_000);
        assert!((worker_role.totals.cache_hit_pct.unwrap() - 50.0).abs() < 1e-9);

        let cmd_role = json.by_role.iter().find(|g| g.key == "command").unwrap();
        assert_eq!(cmd_role.totals.executions, 1);
        assert_eq!(cmd_role.totals.cache_hit_pct, None);

        // by_provider_model: claude:claude-sonnet-4-5, codex:gpt-5.4, command
        let codex = json
            .by_provider_model
            .iter()
            .find(|g| g.key == "opencode:gpt-5.4")
            .unwrap();
        assert_eq!(codex.totals.executions, 2);
        assert_eq!(codex.totals.duration_ms, 7_000);
    }

    #[test]
    fn redacts_secrets_and_sanitizes_ansi_in_all_outputs() {
        let mut state = sample_state();
        state.workflow = "wf-\x1b[31mred\x1b[0m-super_secret_val".to_string();
        state.executions[0].stage_id = "stage\n|pipe".to_string();
        state.executions[2].fallback_from = Some("Authorization: Bearer tok_abc_123".to_string());

        let md = render_usage_markdown(&state, &["super_secret_val"]);
        assert!(!md.contains("super_secret_val"), "{md}");
        assert!(!md.contains("tok_abc_123"), "{md}");
        assert!(!md.contains("\x1b["), "{md}");
        assert!(md.contains("[REDACTED]"), "{md}");
        assert!(md.contains("stage \\|pipe"), "{md}");

        let json = build_usage_json(&state, &["super_secret_val"]);
        assert!(!json.summary.workflow.contains("super_secret_val"));
        assert!(!json.summary.workflow.contains("\x1b["));
        assert!(!json.executions[2]
            .fallback_from
            .as_deref()
            .unwrap()
            .contains("tok_abc_123"));
    }

    #[test]
    fn write_usage_report_creates_files_and_refuses_symlinks_and_bad_run_ids() {
        let tmp = TempDir::new().unwrap();
        let state = sample_state();
        let usage_dir = tmp.path().join(".loops").join("loop-usage");

        write_usage_report(&usage_dir, &state, &[]).expect("should write usage report");
        let md_path = usage_dir.join(format!("{}.md", state.run_id));
        let json_path = usage_dir.join(format!("{}.json", state.run_id));
        assert!(md_path.is_file());
        assert!(json_path.is_file());

        let parsed: UsageReportJson =
            serde_json::from_slice(&fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(parsed.schema_version, 1);

        // Refuse symlink on usage_dir
        let real_dir = tmp.path().join("real_dir");
        fs::create_dir(&real_dir).unwrap();
        let sym_dir = tmp.path().join("sym_dir");
        symlink(&real_dir, &sym_dir).unwrap();
        let err = write_usage_report(&sym_dir, &state, &[]).unwrap_err();
        assert!(err.to_string().contains("link simbólico"), "{err}");

        // Refuse symlink on target .md file
        let target_file = tmp.path().join("victim.md");
        fs::write(&target_file, "keep").unwrap();
        let bad_md_dir = tmp.path().join("bad_md");
        fs::create_dir(&bad_md_dir).unwrap();
        symlink(
            &target_file,
            bad_md_dir.join(format!("{}.md", state.run_id)),
        )
        .unwrap();
        let err = write_usage_report(&bad_md_dir, &state, &[]).unwrap_err();
        assert!(err.to_string().contains("link simbólico"), "{err}");
        assert_eq!(fs::read_to_string(&target_file).unwrap(), "keep");

        // Refuse symlink on target .json file
        let bad_json_dir = tmp.path().join("bad_json");
        fs::create_dir(&bad_json_dir).unwrap();
        symlink(
            &target_file,
            bad_json_dir.join(format!("{}.json", state.run_id)),
        )
        .unwrap();
        let err = write_usage_report(&bad_json_dir, &state, &[]).unwrap_err();
        assert!(err.to_string().contains("link simbólico"), "{err}");
        assert_eq!(fs::read_to_string(&target_file).unwrap(), "keep");

        // Refuse path traversal in run_id
        for bad_id in ["../evil", "a/b", "a\\b", ".", "..", ""] {
            let mut bad_state = sample_state();
            bad_state.run_id = bad_id.to_string();
            assert!(
                write_usage_report(&usage_dir, &bad_state, &[]).is_err(),
                "expected error for run_id={bad_id:?}"
            );
        }
    }

    #[test]
    fn backwards_compat_old_usage_json_deserializes_and_filters_by_run_id() {
        let legacy_json = r#"{
            "schema_version": 1,
            "summary": {
                "run_id": "20261201-120000-abcd",
                "workflow": "legacy-wf",
                "status": "PASS",
                "current_cycle": 1,
                "max_cycles": 2,
                "gate_retries_used": 0,
                "escalate_count": 0,
                "fallback_count": 0,
                "model_switches": [],
                "total_duration_ms": 5000
            },
            "executions": [
                {
                    "cycle": 1,
                    "cycle_label": "c1",
                    "stage_id": "implement",
                    "role": "worker",
                    "provider_model": "claude:claude-sonnet-4-5",
                    "turns": 3,
                    "input_tokens": 1000,
                    "output_tokens": 200,
                    "cache_read_tokens": 1000,
                    "cache_hit_pct": 50.0,
                    "cost_usd": 0.05,
                    "duration_ms": 5000,
                    "outcome": "OK",
                    "result_label": "OK"
                }
            ],
            "totals": {
                "executions": 1,
                "turns": 3,
                "turns_partial": false,
                "input_tokens": 1000,
                "input_tokens_partial": false,
                "output_tokens": 200,
                "output_tokens_partial": false,
                "cache_read_tokens": 1000,
                "cache_read_tokens_partial": false,
                "cache_hit_pct": 50.0,
                "cost_usd": 0.05,
                "cost_usd_partial": false,
                "duration_ms": 5000
            },
            "by_role": [],
            "by_provider_model": []
        }"#;

        let mut report: UsageReportJson = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(report.summary.started_at_ms, None);
        assert_eq!(report.summary.finished_at_ms, None);
        assert_eq!(report.executions[0].stop_kind, None);

        let expected_ts = parse_since_ms("2026-12-01T12:00:00Z").unwrap();
        assert_eq!(run_started_at_ms(&report), Some(expected_ts));

        // Also supports <workflow>-YYYYMMDD-HHMMSS-... prefix
        report.summary.run_id = "my-wf-20261202-083015-xyz".to_string();
        assert_eq!(
            run_started_at_ms(&report),
            Some(parse_since_ms("2026-12-02T08:30:15Z").unwrap())
        );

        let before_cutoff = parse_since_ms("2026-12-02").unwrap();
        let after_cutoff = parse_since_ms("2026-12-03").unwrap();
        assert_eq!(
            compute_loop_stats(
                &[report.clone()],
                Some(before_cutoff),
                Some("2026-12-02"),
                StatsGroupBy::Workflow
            )
            .total_runs,
            1
        );
        assert_eq!(
            compute_loop_stats(
                &[report],
                Some(after_cutoff),
                Some("2026-12-03"),
                StatsGroupBy::Workflow
            )
            .total_runs,
            0
        );
    }

    #[test]
    fn parse_since_ms_handles_dates_rfc3339_and_invalid_inputs() {
        let day_ms = parse_since_ms("2026-12-01").unwrap();
        let rfc_ms = parse_since_ms("2026-12-01T00:00:00Z").unwrap();
        assert_eq!(day_ms, rfc_ms);

        let offset_ms = parse_since_ms("2026-12-01T02:00:00+02:00").unwrap();
        assert_eq!(offset_ms, day_ms);

        for invalid in ["", "   ", "2026/12/01", "not-a-date", "2026-13-01"] {
            assert!(
                parse_since_ms(invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn build_usage_json_populates_timestamps_and_stop_kind() {
        use crate::loops::state::StopDiagnostic;

        let mut state = sample_state();
        state.executions[0].stop = Some(StopDiagnostic {
            last_event: Some("assistant_delta".to_string()),
            last_output_at_ms: Some(12_000),
            silent_ms: 30_000,
            cli_alive: true,
            running_tools: None,
            processes: Vec::new(),
            processes_total: 0,
            limit: Some(StopLimit::Stall),
            limit_secs: Some(30),
            tool_signal: None,
        });
        state.executions[1].stop = Some(StopDiagnostic {
            last_event: None,
            last_output_at_ms: None,
            silent_ms: 40_000,
            cli_alive: true,
            running_tools: None,
            processes: Vec::new(),
            processes_total: 0,
            limit: Some(StopLimit::Stall),
            limit_secs: Some(40),
            tool_signal: None,
        });
        state.executions[2].stop = Some(StopDiagnostic {
            last_event: Some("tool_use".to_string()),
            last_output_at_ms: Some(20_000),
            silent_ms: 60_000,
            cli_alive: true,
            running_tools: Some(vec!["cargo".to_string()]),
            processes: Vec::new(),
            processes_total: 1,
            limit: Some(StopLimit::ToolStall),
            limit_secs: Some(60),
            tool_signal: None,
        });

        let mut extra_exec = state.executions[0].clone();
        extra_exec.stop = None;
        extra_exec.outcome = "ERROR".to_string();
        extra_exec.error = Some("processo terminou sem saída".to_string());
        state.executions.push(extra_exec);

        let json = build_usage_json(&state, &[]);
        assert_eq!(json.summary.started_at_ms, Some(10_000));
        assert_eq!(json.summary.finished_at_ms, Some(25_000));
        assert_eq!(json.executions[0].stop_kind.as_deref(), Some("stall"));
        assert_eq!(json.executions[1].stop_kind.as_deref(), Some("zero_output"));
        assert_eq!(json.executions[2].stop_kind.as_deref(), Some("tool_stall"));
        assert_eq!(json.executions[3].stop_kind.as_deref(), Some("zero_output"));
    }

    #[test]
    fn load_usage_reports_handles_missing_dir_symlinks_and_corrupt_files() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let (reports, skipped) = load_usage_reports(&missing).unwrap();
        assert!(reports.is_empty());
        assert_eq!(skipped, 0);

        let usage_dir = tmp.path().join("usage");
        fs::create_dir(&usage_dir).unwrap();
        let state = sample_state();
        write_usage_report(&usage_dir, &state, &[]).unwrap();

        // Corrupt JSON file -> counted in skipped
        fs::write(usage_dir.join("broken.json"), "{ not valid json").unwrap();
        // Non-json file -> ignored
        fs::write(usage_dir.join("notes.txt"), "ignore me").unwrap();
        // Symlinked JSON file -> ignored
        let outside = tmp.path().join("outside.json");
        fs::write(&outside, "{}").unwrap();
        symlink(&outside, usage_dir.join("sym.json")).unwrap();

        let (reports, skipped) = load_usage_reports(&usage_dir).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].summary.run_id, state.run_id);
        assert_eq!(skipped, 1);
    }

    #[test]
    fn compute_loop_stats_groups_by_workflow_provider_and_model() {
        let mut r1 = build_usage_json(&sample_state(), &[]);
        r1.executions[0].stop_kind = Some("stall".to_string());
        r1.executions[1].stop_kind = Some("zero_output".to_string());
        r1.executions[2].stop_kind = Some("tool_stall".to_string());

        let mut s2 = sample_state();
        s2.run_id = "20261202-100000-efgh".to_string();
        s2.workflow = "fix-bug".to_string();
        s2.status = RunStatus::Escalate;
        s2.started_at_ms = parse_since_ms("2026-12-02T10:00:00Z").unwrap();
        s2.executions.truncate(1);
        let r2 = build_usage_json(&s2, &[]);

        let reports = vec![r1, r2];

        // Group by Workflow
        let by_wf = compute_loop_stats(&reports, None, None, StatsGroupBy::Workflow);
        assert_eq!(by_wf.group_by, "workflow");
        assert_eq!(by_wf.total_runs, 2);
        assert_eq!(by_wf.pass_runs, 1);
        assert_eq!(by_wf.escalate_runs, 1);
        assert_eq!(by_wf.totals.executions, 4);
        assert_eq!(by_wf.totals.turns, 10);
        assert_eq!(by_wf.totals.input_tokens, 5_000);
        assert_eq!(by_wf.totals.output_tokens, 1_200);
        assert_eq!(by_wf.totals.cache_read_tokens, 3_000);
        assert!((by_wf.totals.cache_hit_pct.unwrap() - 37.5).abs() < 1e-9);
        assert!((by_wf.totals.cost_usd - 0.32).abs() < 1e-9);
        assert_eq!(by_wf.totals.gate_retries, 1);
        assert_eq!(by_wf.totals.escalates, 1);
        assert_eq!(by_wf.totals.fallbacks, 1);
        assert_eq!(
            by_wf.totals.stalls,
            StallBreakdown {
                stall: 1,
                tool_stall: 1,
                zero_output: 1,
            }
        );

        let wf_cr = by_wf.rows.iter().find(|r| r.key == "code-review").unwrap();
        assert_eq!(wf_cr.runs, 1);
        assert_eq!(wf_cr.pass_runs, 1);
        assert_eq!(wf_cr.executions, 3);

        // Group by Provider: opencode touched in both runs; claude & command touched in 1 run
        let by_prov = compute_loop_stats(&reports, None, None, StatsGroupBy::Provider);
        let opencode = by_prov.rows.iter().find(|r| r.key == "opencode").unwrap();
        assert_eq!(opencode.runs, 2);
        assert_eq!(opencode.pass_runs, 1);
        assert_eq!(opencode.executions, 2);
        assert_eq!(opencode.input_tokens, 2_000);
        assert_eq!(opencode.cache_read_tokens, 2_000);
        assert!((opencode.cache_hit_pct.unwrap() - 50.0).abs() < 1e-9);
        assert_eq!(opencode.stalls.stall, 1);

        let claude = by_prov.rows.iter().find(|r| r.key == "claude").unwrap();
        assert_eq!(claude.runs, 1);
        assert_eq!(claude.pass_runs, 1);
        assert_eq!(claude.escalates, 1);
        assert_eq!(claude.fallbacks, 1);
        assert_eq!(claude.stalls.tool_stall, 1);

        let cmd = by_prov.rows.iter().find(|r| r.key == "command").unwrap();
        assert_eq!(cmd.gate_retries, 1);
        assert_eq!(cmd.stalls.zero_output, 1);

        // Group by Model
        let by_model = compute_loop_stats(&reports, None, None, StatsGroupBy::Model);
        let gpt = by_model.rows.iter().find(|r| r.key == "gpt-5.4").unwrap();
        assert_eq!(gpt.runs, 2);
        assert_eq!(gpt.executions, 2);
        let sonnet = by_model
            .rows
            .iter()
            .find(|r| r.key == "claude-sonnet-4-5")
            .unwrap();
        assert_eq!(sonnet.runs, 1);
        assert_eq!(sonnet.executions, 1);
    }

    #[test]
    fn render_loop_stats_table_formats_rows_totals_and_empty_state() {
        let empty = compute_loop_stats(&[], None, Some("2026-12-01"), StatsGroupBy::Workflow);
        let empty_out = render_loop_stats_table(&empty);
        assert!(empty_out.contains("desde 2026-12-01"), "{empty_out}");
        assert!(empty_out.contains("(nenhum dado)"), "{empty_out}");

        let mut report = build_usage_json(&sample_state(), &[]);
        report.executions[0].stop_kind = Some("stall".to_string());
        report.executions[1].stop_kind = Some("zero_output".to_string());
        report.executions[2].stop_kind = Some("tool_stall".to_string());

        let mut stats = compute_loop_stats(&[report], None, None, StatsGroupBy::Provider);
        stats.skipped_files = 2;
        let table = render_loop_stats_table(&stats);
        assert!(
            table.contains("Loop Stats (por provider), 2 arquivos ignorados"),
            "{table}"
        );
        assert!(table.contains("Provider"), "{table}");
        assert!(table.contains("opencode"), "{table}");
        assert!(table.contains("claude"), "{table}");
        assert!(table.contains("command"), "{table}");
        assert!(table.contains("TOTAL"), "{table}");
        assert!(
            table.contains("Stalls: stall=1, tool_stall=1, zero_output=1"),
            "{table}"
        );
    }

    fn history(
        run_id: &str,
        workflow: &str,
        project: &str,
        campaign: &str,
        status: &str,
        failure_kind: Option<&str>,
        started_at_ms: i64,
    ) -> LoopRunHistoryRecord {
        LoopRunHistoryRecord {
            run_id: run_id.to_string(),
            project_root: Some(project.to_string()),
            campaign_id: Some(campaign.to_string()),
            ticket_id: None,
            workflow: workflow.to_string(),
            status: status.to_string(),
            failure_kind: failure_kind.map(str::to_string),
            reason: None,
            summary: Some(format!("summary for {run_id}")),
            branch: None,
            commit_sha: None,
            current_cycle: 1,
            max_cycles: 2,
            files: Vec::new(),
            resumed_from: None,
            execution_mode: Some("headless".to_string()),
            started_at_ms: Some(started_at_ms),
            finished_at_ms: Some(started_at_ms + 1_000),
            duration_ms: 1_000,
            rework_json: None,
            cleaned_at_ms: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage(
        run_id: &str,
        seq: i64,
        provider: &str,
        model: &str,
        turns: u64,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cost_usd: f64,
    ) -> LoopStageExecutionRecord {
        LoopStageExecutionRecord {
            run_id: run_id.to_string(),
            seq,
            cycle: 1,
            gate_retry: None,
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider: Some(provider.to_string()),
            model: Some(model.to_string()),
            outcome: "OK".to_string(),
            verdict: None,
            stop_kind: None,
            fallback_from: None,
            escalated_from_cycle: None,
            turns: Some(turns),
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_read_tokens: Some(cache_read_tokens),
            cost_usd: Some(cost_usd),
            duration_ms: 1_000,
            started_at_ms: 1_000,
            finished_at_ms: Some(2_000),
            failure_kind: None,
        }
    }

    fn stats_fixture() -> (tempfile::TempDir, OrchStore, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let usage_dir = tmp.path().join("loop-usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        let store = OrchStore::open_in_memory().unwrap();

        store
            .record_loop_run_history(&history(
                "run-a",
                "code-review",
                "/repo/alpha",
                "camp-1",
                "PASS",
                None,
                10_000,
            ))
            .unwrap();
        store
            .replace_loop_stage_executions(
                "run-a",
                &[stage("run-a", 0, "claude", "sonnet", 2, 100, 40, 20, 0.01)],
            )
            .unwrap();
        store
            .record_loop_run_history(&history(
                "run-b",
                "fix-bug",
                "/repo/beta",
                "camp-2",
                "ERROR",
                Some("gate_failed"),
                20_000,
            ))
            .unwrap();
        store
            .replace_loop_stage_executions(
                "run-b",
                &[stage("run-b", 0, "agy", "gemini-test", 1, 50, 20, 5, 0.0)],
            )
            .unwrap();
        store
            .record_loop_run_history(&history(
                "run-c",
                "code-review",
                "/repo/alpha",
                "camp-1",
                "ESCALATE",
                Some("review_rejected"),
                30_000,
            ))
            .unwrap();
        store
            .replace_loop_stage_executions(
                "run-c",
                &[stage("run-c", 0, "claude", "opus", 3, 200, 80, 40, 0.02)],
            )
            .unwrap();

        // Legacy report absent from the DB is imported; a duplicate run_id is skipped.
        let legacy = build_usage_json(&sample_state(), &[]);
        std::fs::write(
            usage_dir.join("20261201-120000-abcd.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let mut duplicate = legacy.clone();
        duplicate.summary.run_id = "run-a".to_string();
        std::fs::write(
            usage_dir.join("run-a.json"),
            serde_json::to_vec(&duplicate).unwrap(),
        )
        .unwrap();
        (tmp, store, usage_dir)
    }

    #[test]
    fn stats_read_orch_db_filters_groupings_and_imports_legacy() {
        let (_tmp, store, usage_dir) = stats_fixture();
        let (runs, skipped) = load_stats_runs(&store, Some(&usage_dir)).unwrap();
        assert_eq!(skipped, 0);
        let ids: BTreeSet<&str> = runs.iter().map(|r| r.run_id.as_str()).collect();
        assert!(ids.contains("run-a"));
        assert!(ids.contains("20261201-120000-abcd"));
        assert_eq!(
            runs.iter()
                .filter(|r| r.run_id == "20261201-120000-abcd")
                .count(),
            1
        );

        let all = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter::default(),
            None,
            StatsGroupBy::Workflow,
        );
        assert_eq!(all.total_runs, 4);

        let since = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                since_ms: Some(15_000),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Workflow,
        );
        assert_eq!(since.total_runs, 2);

        let until = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                until_ms: Some(15_000),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Workflow,
        );
        assert_eq!(until.total_runs, 2);

        let project = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                project: Some("alpha".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Project,
        );
        assert_eq!(project.total_runs, 2);
        assert_eq!(project.rows.len(), 1);
        assert_eq!(project.rows[0].key, "/repo/alpha");

        let campaign = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                campaign: Some("camp-2".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Campaign,
        );
        assert_eq!(campaign.total_runs, 1);
        assert_eq!(campaign.rows[0].key, "camp-2");

        let by_failure = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                failure_kind: Some("review_rejected".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::FailureKind,
        );
        assert_eq!(by_failure.total_runs, 1);
        assert_eq!(by_failure.rows[0].key, "review_rejected");

        let by_model = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                model: Some("opus".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Model,
        );
        assert_eq!(by_model.total_runs, 1);
        assert_eq!(by_model.totals.executions, 1);
        assert_eq!(by_model.rows[0].key, "opus");

        let by_status = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                status: Some("ERROR".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Workflow,
        );
        assert_eq!(by_status.total_runs, 1);
        assert_eq!(by_status.rows[0].key, "fix-bug");

        let by_workflow = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                workflow: Some("code-review".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::Project,
        );
        assert_eq!(by_workflow.total_runs, 3);
        let keys: BTreeSet<&str> = by_workflow.rows.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains("/repo/alpha"));
        assert!(keys.contains("-"));
    }

    #[test]
    fn stats_imports_legacy_report_for_migrated_placeholder_row() {
        let tmp = tempfile::tempdir().unwrap();
        let usage_dir = tmp.path().join("loop-usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        let store = OrchStore::open_in_memory().unwrap();
        let run_id = "20261205-133000-mig1";

        // A row migrated from `loop_runs`: final status, but no structured
        // history and no stage executions recorded yet.
        let mut placeholder = LoopRunHistoryRecord::empty(run_id);
        placeholder.workflow = "code-review".to_string();
        placeholder.status = "ERROR".to_string();
        placeholder.project_root = Some("/repo/migrated".to_string());
        placeholder.campaign_id = Some("camp-mig".to_string());
        placeholder.failure_kind = Some("gate_failed".to_string());
        store.record_loop_run_history(&placeholder).unwrap();

        let mut legacy = build_usage_json(&sample_state(), &[]);
        legacy.summary.run_id = run_id.to_string();
        legacy.summary.started_at_ms = None;
        legacy.summary.finished_at_ms = None;
        std::fs::write(
            usage_dir.join(format!("{run_id}.json")),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        let (runs, skipped) = load_stats_runs(&store, Some(&usage_dir)).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(runs.iter().filter(|r| r.run_id == run_id).count(), 1);
        let run = runs.iter().find(|r| r.run_id == run_id).unwrap();
        assert!(
            !run.executions.is_empty(),
            "legacy executions must be imported"
        );
        assert_eq!(run.executions.len(), legacy.executions.len());
        assert_eq!(run.project, "/repo/migrated");
        assert_eq!(run.campaign, "camp-mig");
        assert_eq!(run.failure_kind.as_deref(), Some("gate_failed"));
        assert_eq!(run.started_at_ms, parse_run_id_timestamp_ms(run_id));
    }

    #[test]
    fn stats_json_and_csv_emit_new_dimensions() {
        let (_tmp, store, usage_dir) = stats_fixture();
        let (runs, _) = load_stats_runs(&store, Some(&usage_dir)).unwrap();
        let stats = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                project: Some("/repo/alpha".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::FailureKind,
        );

        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["group_by"], "failure_kind");
        assert_eq!(json["total_runs"], 2);
        assert!(json["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == "-"));

        let csv = render_loop_stats_csv(&stats);
        let lines: Vec<&str> = csv.lines().collect();
        assert!(lines[0].starts_with("group_by,key,runs,"), "{}", lines[0]);
        assert_eq!(lines.len(), stats.rows.len() + 2, "{csv}");
        assert!(csv.contains("TOTAL"), "{csv}");
        assert!(csv.contains("failure_kind,-,"), "{csv}");
    }

    #[test]
    fn stats_aggregate_and_render_rework_metrics() {
        let mut first = stats_run("run-rw1", "PASS", None, 1_000, 1, Vec::new());
        first.rework = ReworkMetrics {
            command_stage_reruns: 2,
            cache_hits: 3,
            cache_misses: 1,
            cold_builds: 1,
            cycle_retries: 1,
            resume_chain_depth: 2,
        };
        let mut second = stats_run(
            "run-rw2",
            "ERROR",
            Some("gate_failed"),
            1_000,
            1,
            Vec::new(),
        );
        second.rework = ReworkMetrics {
            command_stage_reruns: 1,
            cache_hits: 2,
            cache_misses: 2,
            cold_builds: 0,
            cycle_retries: 2,
            resume_chain_depth: 3,
        };
        let stats = compute_loop_stats_with_filter(
            &[first, second],
            &StatsFilter::default(),
            None,
            StatsGroupBy::Workflow,
        );

        assert_eq!(stats.totals.command_stage_reruns, 3);
        assert_eq!(stats.totals.cache_hits, 5);
        assert_eq!(stats.totals.cache_misses, 3);
        assert_eq!(stats.totals.cold_builds, 1);
        assert_eq!(stats.totals.cycle_retries, 3);
        assert_eq!(stats.totals.resume_chain_depth, 5);
        let row = stats.rows.iter().find(|row| row.key == "wf").unwrap();
        assert_eq!(row.command_stage_reruns, 3);
        assert_eq!(row.cache_hits, 5);

        let table = render_loop_stats_table(&stats);
        assert!(table.contains("Rework (R/H/M/C/Y/D)"), "{table}");
        assert!(
            table.contains(
                "Rework: command_stage_reruns=3, cache_hits=5, cache_misses=3, cold_builds=1, cycle_retries=3, resume_chain_depth=5"
            ),
            "{table}"
        );

        let csv = render_loop_stats_csv(&stats);
        assert!(csv.contains("command_stage_reruns"), "{csv}");
        assert!(
            csv.contains("3,5,3,1,3,5"),
            "rework counters missing from TOTAL row: {csv}"
        );

        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["totals"]["command_stage_reruns"], 3);
        assert_eq!(json["totals"]["cache_hits"], 5);
        assert_eq!(json["totals"]["resume_chain_depth"], 5);
    }

    #[test]
    fn parse_until_ms_accepts_dates_rfc3339_and_rejects_invalid() {
        let end_of_day = parse_until_ms("2026-12-01").unwrap();
        let midday = parse_until_ms("2026-12-01T12:00:00Z").unwrap();
        assert!(midday < end_of_day);
        assert!(parse_until_ms("").is_err());
        assert!(parse_until_ms("nope").is_err());
    }
    fn stats_run(
        run_id: &str,
        status: &str,
        failure_kind: Option<&str>,
        duration_ms: u64,
        cycles: u32,
        execs: Vec<UsageExecutionJson>,
    ) -> StatsRun {
        StatsRun {
            run_id: run_id.to_string(),
            workflow: "wf".to_string(),
            project: "/repo".to_string(),
            campaign: String::new(),
            status: status.to_string(),
            failure_kind: failure_kind.map(str::to_string),
            started_at_ms: Some(1_000),
            duration_ms,
            cycles,
            rework: ReworkMetrics::default(),
            executions: execs,
        }
    }

    fn exec(
        provider: &str,
        model: &str,
        cost: f64,
        outcome: &str,
        failure_kind: Option<&str>,
    ) -> UsageExecutionJson {
        UsageExecutionJson {
            cycle: 1,
            gate_retry: None,
            cycle_label: "1".to_string(),
            stage_id: "implement".to_string(),
            role: "worker".to_string(),
            provider_model: format!("{provider}:{model}"),
            turns: Some(1),
            input_tokens: Some(10),
            output_tokens: Some(5),
            cache_read_tokens: Some(0),
            cache_hit_pct: Some(0.0),
            cost_usd: Some(cost),
            duration_ms: 100,
            outcome: outcome.to_string(),
            verdict: None,
            fallback_from: None,
            escalated_from_cycle: None,
            stop_kind: None,
            failure_kind: failure_kind.map(str::to_string),
            result_label: outcome.to_string(),
        }
    }

    #[test]
    fn cost_benefit_computes_pass_rate_median_cycles_and_cost_per_pass() {
        let runs = vec![
            stats_run(
                "r1",
                "PASS",
                None,
                1_000,
                2,
                vec![exec("claude", "sonnet", 0.10, "PASS", None)],
            ),
            stats_run(
                "r2",
                "PASS",
                None,
                3_000,
                4,
                vec![exec("claude", "sonnet", 0.20, "PASS", None)],
            ),
            stats_run(
                "r3",
                "ERROR",
                Some("gate_failed"),
                2_000,
                1,
                vec![exec("claude", "sonnet", 0.30, "ERROR", Some("gate_failed"))],
            ),
            stats_run(
                "r4",
                "ERROR",
                Some("infra"),
                5_000,
                1,
                vec![exec("agy", "gemini", 0.0, "ERROR", Some("infra"))],
            ),
        ];
        let report =
            compute_cost_benefit(&runs, &StatsFilter::default(), None, StatsGroupBy::Model);
        assert_eq!(report.group_by, "model");
        assert_eq!(report.total_runs, 4);
        assert_eq!(report.pass_runs, 2);
        assert!((report.pass_rate - 0.5).abs() < 1e-9);
        assert_eq!(report.median_duration_ms, 2_500);
        assert!((report.avg_cycles - 2.0).abs() < 1e-9);
        assert!((report.avg_cost_per_pass_usd.unwrap() - 0.30).abs() < 1e-9);
        assert_eq!(report.failure_kinds.get("gate_failed"), Some(&1));
        assert_eq!(report.failure_kinds.get("infra"), Some(&1));

        let sonnet = report.rows.iter().find(|r| r.key == "sonnet").unwrap();
        assert_eq!(sonnet.runs, 3);
        assert_eq!(sonnet.pass_runs, 2);
        assert!((sonnet.pass_rate - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(sonnet.median_duration_ms, 2_000);
        assert!((sonnet.avg_cycles - 7.0 / 3.0).abs() < 1e-9);
        assert!((sonnet.avg_cost_per_pass_usd.unwrap() - 0.30).abs() < 1e-9);

        let gemini = report.rows.iter().find(|r| r.key == "gemini").unwrap();
        assert_eq!(gemini.pass_runs, 0);
        assert_eq!(gemini.avg_cost_per_pass_usd, None);

        let table = render_cost_benefit_table(&report);
        assert!(table.contains("PASS%"), "{table}");
        assert!(table.contains("Custo/PASS"), "{table}");
        assert!(table.contains("sonnet"), "{table}");
        let csv = render_cost_benefit_csv(&report);
        assert!(
            csv.starts_with("group_by,key,runs,pass_runs,pass_rate"),
            "{csv}"
        );
        assert!(csv.contains("TOTAL"), "{csv}");
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("avg_cost_per_pass_usd").is_some());
        assert_eq!(json["rows"].as_array().unwrap().len(), report.rows.len());
    }

    #[test]
    fn stats_group_by_and_filter_support_no_progress_and_budget_exceeded() {
        let r1 = stats_run(
            "run-np",
            "ESCALATE",
            Some("no_progress"),
            1_000,
            2,
            vec![exec(
                "claude",
                "sonnet",
                0.1,
                "NO_PROGRESS",
                Some("no_progress"),
            )],
        );
        let r2 = stats_run(
            "run-be",
            "ESCALATE",
            Some("budget_exceeded"),
            2_000,
            1,
            vec![exec(
                "claude",
                "sonnet",
                0.5,
                "BUDGET_EXCEEDED",
                Some("budget_exceeded"),
            )],
        );

        let runs = vec![r1, r2];
        let grouped = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter::default(),
            None,
            StatsGroupBy::FailureKind,
        );
        let keys: Vec<&str> = grouped.rows.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"no_progress"), "{keys:?}");
        assert!(keys.contains(&"budget_exceeded"), "{keys:?}");

        let only_budget = compute_loop_stats_with_filter(
            &runs,
            &StatsFilter {
                failure_kind: Some("budget_exceeded".to_string()),
                ..StatsFilter::default()
            },
            None,
            StatsGroupBy::FailureKind,
        );
        assert_eq!(only_budget.total_runs, 1);
        assert_eq!(only_budget.rows[0].key, "budget_exceeded");
    }
}
