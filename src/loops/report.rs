use crate::loops::artifacts::MAX_ARTIFACT_BYTES;
use crate::loops::state::{
    redact_loop_text, sanitize_single_line, sum_usage, Execution, RunState, RunStatus, StopLimit,
};
use crate::loops::verdict::MAX_SUMMARY_CHARS;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::LazyLock;

static ANSI_CSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid CSI regex"));
static ANSI_OSC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("valid OSC regex"));

pub(crate) fn sanitize_line(raw: &str, max_chars: Option<usize>, extra_secrets: &[&str]) -> String {
    let single = sanitize_single_line(raw, max_chars);
    let redacted = redact_loop_text(&single, extra_secrets);
    match max_chars {
        Some(limit) => redacted
            .chars()
            .take(limit)
            .collect::<String>()
            .trim()
            .to_string(),
        None => redacted,
    }
}

pub(crate) fn sanitize_multiline(raw: &str, extra_secrets: &[&str]) -> String {
    let without_osc = ANSI_OSC_RE.replace_all(raw, "");
    let without_csi = ANSI_CSI_RE.replace_all(&without_osc, "");
    let mut clean = String::with_capacity(without_csi.len());
    for ch in without_csi.chars() {
        let code = ch as u32;
        if ch == '\n' {
            clean.push('\n');
        } else if ch == '\t' {
            clean.push(' ');
        } else if code <= 0x1F || (0x7F..=0x9F).contains(&code) {
            continue;
        } else {
            clean.push(ch);
        }
    }
    redact_loop_text(&clean, extra_secrets).trim().to_string()
}

pub(crate) fn escape_table_cell(raw: &str) -> String {
    raw.replace('|', "\\|")
}

pub(crate) fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        let mins = secs / 60;
        let rem_secs = secs % 60;
        format!("{mins}m {rem_secs}s")
    }
}

fn read_artifact_safe(dir: &Path, name: &str) -> Option<String> {
    let path = dir.join(name);
    let raw_path = path.to_str()?;
    let c_path = CString::new(raw_path).ok()?;
    // SAFETY: c_path is NUL-terminated; O_NOFOLLOW refuses symlinks and O_NONBLOCK avoids blocking on FIFOs.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is a newly opened descriptor owned by us.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: owned_fd is a valid open file descriptor.
    if unsafe { libc::fstat(owned_fd.as_raw_fd(), &mut st) } < 0 {
        return None;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    if st.st_size < 0 || st.st_size as usize > MAX_ARTIFACT_BYTES {
        return None;
    }
    let file = File::from(owned_fd);
    let mut buf = Vec::with_capacity(st.st_size as usize);
    file.take((MAX_ARTIFACT_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_ARTIFACT_BYTES {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub(crate) fn parse_cycle_artifact(name: &str) -> Option<(u32, u32, &str)> {
    let rest = name.strip_prefix('c')?;
    let (cycle_str, after_cycle) = rest.split_once('-')?;
    let cycle: u32 = cycle_str.parse().ok()?;
    if cycle == 0 {
        return None;
    }
    if let Some(g_rest) = after_cycle.strip_prefix('g') {
        if let Some((g_str, writes)) = g_rest.split_once('-') {
            if !g_str.is_empty() && g_str.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(gate_retry) = g_str.parse::<u32>() {
                    return Some((cycle, gate_retry, writes));
                }
            }
        }
    }
    Some((cycle, u32::MAX, after_cycle))
}

/// Every text artifact of the run: `input.md` first, then the current ones, then each cycle's copy,
/// which tells why an earlier cycle was rejected.
fn artifact_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| {
                    (n.ends_with(".md") || n.ends_with(".log") || n.ends_with(".txt"))
                        && n != "report.md"
                })
                .collect()
        })
        .unwrap_or_default();
    let sort_key = |n: &String| -> (bool, u32, u32, String) {
        match parse_cycle_artifact(n) {
            Some((cycle, gate_retry, _)) => (true, cycle, gate_retry, n.clone()),
            None => (n != "input.md", 0, 0, n.clone()),
        }
    };
    names.sort_by_key(sort_key);
    // The last copy of each artifact equals the current file.
    let text = |n: &str| std::fs::read(dir.join(n)).ok();
    let current: Vec<String> = names
        .iter()
        .filter(|n| parse_cycle_artifact(n).is_none())
        .cloned()
        .collect();
    names.retain(|n| match parse_cycle_artifact(n) {
        None => true,
        Some((_, _, writes)) => !current.iter().any(|c| c == writes && text(n) == text(c)),
    });
    names
}

fn fence_for(content: &str) -> String {
    let mut max_run = 2usize;
    let mut cur = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            cur += 1;
            if cur > max_run {
                max_run = cur;
            }
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run + 1)
}

/// One row of the chronological timeline shared by `loop report` and `loop inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub cycle: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_retry: Option<u32>,
    pub stage_id: String,
    pub role: String,
    pub provider_model: String,
    pub outcome: String,
    pub duration_ms: u64,
    pub tool_extensions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated_from_cycle: Option<u32>,
}

impl TimelineEntry {
    pub fn cycle_label(&self) -> String {
        match self.gate_retry {
            Some(n) => format!("{} (g{n})", self.cycle),
            None => self.cycle.to_string(),
        }
    }
}

pub fn timeline_entries(state: &RunState, extra_secrets: &[&str]) -> Vec<TimelineEntry> {
    state
        .executions
        .iter()
        .map(|exec| {
            let skipped = exec.outcome == "SKIPPED";
            let provider_model = if skipped {
                "-".to_string()
            } else {
                match (exec.provider, exec.model.as_deref()) {
                    (Some(p), Some(m)) if !m.trim().is_empty() => {
                        format!("{p}:{}", sanitize_line(m, None, extra_secrets))
                    }
                    (Some(p), _) => p.as_str().to_string(),
                    (None, _) => exec
                        .command
                        .as_deref()
                        .map(|c| sanitize_line(c, Some(80), extra_secrets))
                        .filter(|c| !c.is_empty())
                        .unwrap_or_else(|| "command".to_string()),
                }
            };
            TimelineEntry {
                cycle: exec.cycle,
                gate_retry: exec.gate_retry,
                stage_id: sanitize_line(&exec.stage_id, None, extra_secrets),
                role: sanitize_line(&exec.role, None, extra_secrets),
                provider_model,
                outcome: if skipped {
                    "SKIPPED (lazy: nenhum gatilho acionado)".to_string()
                } else {
                    sanitize_line(&exec.outcome, None, extra_secrets)
                },
                duration_ms: exec.duration_ms,
                tool_extensions: exec.tool_extensions.unwrap_or(0),
                fallback_from: exec
                    .fallback_from
                    .as_deref()
                    .map(|value| sanitize_line(value, None, extra_secrets)),
                escalated_from_cycle: exec.escalated_from_cycle,
            }
        })
        .collect()
}

fn render_rework_section(state: &RunState) -> String {
    let rework = &state.rework;
    let mut out = String::new();
    let _ = writeln!(out, "\n## Trabalho refeito\n");
    let _ = writeln!(
        out,
        "- **Etapas `command`/gate reexecutadas:** {}",
        rework.command_stage_reruns
    );
    let _ = writeln!(
        out,
        "- **Cache:** {} hit(s), {} miss(es), {} build(s) a frio",
        rework.cache_hits, rework.cache_misses, rework.cold_builds
    );
    let _ = writeln!(out, "- **Retries de ciclo:** {}", rework.cycle_retries);
    let _ = writeln!(
        out,
        "- **Profundidade da cadeia de resume:** {}",
        rework.resume_chain_depth
    );
    out
}

pub fn render_report(state: &RunState, dir: &Path) -> String {
    render_report_with_secrets(state, dir, &[])
}

pub fn render_report_with_secrets(state: &RunState, dir: &Path, extra_secrets: &[&str]) -> String {
    let mut out = String::new();
    let workflow = sanitize_line(&state.workflow, None, extra_secrets);
    let run_id = sanitize_line(&state.run_id, None, extra_secrets);
    let sandbox = sanitize_line(&state.sandbox, None, extra_secrets);
    let branch = state
        .branch
        .as_deref()
        .map(|b| sanitize_line(b, None, extra_secrets))
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "(nenhuma)".to_string());

    let total_duration_ms = match state.finished_at_ms {
        Some(fin) if fin >= state.started_at_ms => (fin - state.started_at_ms) as u64,
        _ => state.executions.iter().map(|e| e.duration_ms).sum(),
    };
    let totals = sum_usage(&state.executions);

    let _ = writeln!(out, "# Relatório do Loop — {workflow}\n");
    let _ = writeln!(out, "## Resumo\n");
    let _ = writeln!(out, "- **Status:** {}", state.status);
    if let Some(failure_kind) = state.failure_kind {
        let _ = writeln!(
            out,
            "- **Tipo de falha (`failure_kind`):** `{}`",
            failure_kind.as_str()
        );
    }
    let _ = writeln!(out, "- **Run ID:** `{run_id}`");
    if let Some(parent_id) = &state.resumed_from {
        let _ = writeln!(
            out,
            "- **Retomado de:** `{}`",
            sanitize_line(parent_id, None, extra_secrets)
        );
    }
    let _ = writeln!(out, "- **Workflow:** `{workflow}`");
    let _ = writeln!(
        out,
        "- **Ciclos:** {}/{}",
        state.current_cycle, state.max_cycles
    );
    let _ = writeln!(out, "- **Branch:** `{branch}`");
    if let Some(base) = &state.base_commit {
        let _ = writeln!(
            out,
            "- **Commit base:** `{}`",
            sanitize_line(base, None, extra_secrets)
        );
    }
    let _ = writeln!(
        out,
        "- **Duração total:** {}",
        format_duration_ms(total_duration_ms)
    );
    if sandbox == "none" {
        let _ = writeln!(
            out,
            "- **Sandbox:** **SEM SANDBOX** (`none`): o agente rodou com o HOME, a rede e os poderes do seu usuário"
        );
    } else {
        let _ = writeln!(out, "- **Sandbox:** `{sandbox}`");
    }
    if state.sandbox_exposures.is_empty() {
        let _ = writeln!(out, "- **Exposições do sandbox:** nenhuma detectada");
    } else {
        let exposures: Vec<String> = state
            .sandbox_exposures
            .iter()
            .map(|e| sanitize_line(e, None, extra_secrets))
            .collect();
        let _ = writeln!(out, "- **Exposições do sandbox:** {}", exposures.join("; "));
    }
    if let Some(reason) = &state.reason {
        let clean_reason = sanitize_line(reason, None, extra_secrets);
        if !clean_reason.is_empty() {
            let _ = writeln!(out, "- **Motivo:** {clean_reason}");
        }
    }
    for notice in &state.routing_notices {
        let _ = writeln!(
            out,
            "- **Roteamento automático:** etapa `{}`: `{}` -> `{}` após {} falhas consecutivas não-infra em {}h",
            sanitize_line(&notice.stage_id, None, extra_secrets),
            sanitize_line(&notice.from, None, extra_secrets),
            sanitize_line(&notice.to, None, extra_secrets),
            notice.consecutive_failures,
            notice.window_hours,
        );
    }
    let clean_summary = sanitize_line(&state.summary, Some(MAX_SUMMARY_CHARS), extra_secrets);
    if !clean_summary.is_empty() {
        let _ = writeln!(out, "- **Resumo final:** {clean_summary}");
    }

    if let Some(scope) = &state.scope_violation {
        let stage = sanitize_line(&scope.stage_id, None, extra_secrets);
        let violations: Vec<String> = scope
            .violations
            .iter()
            .map(|path| format!("`{}`", sanitize_line(path, None, extra_secrets)))
            .collect();
        let _ = writeln!(out, "\n### Violação de escopo\n");
        let _ = writeln!(out, "- **Etapa:** `{stage}`");
        let _ = writeln!(
            out,
            "- **Arquivos fora de `files:`:** {}",
            violations.join(", ")
        );
        if !scope.stat.trim().is_empty() {
            let stat = sanitize_multiline(&scope.stat, extra_secrets);
            let fence = fence_for(&stat);
            let _ = writeln!(out, "\n**Diffstat dos arquivos excedentes:**\n");
            let _ = writeln!(out, "{fence}text\n{stat}\n{fence}");
        }
        if !scope.diff_excerpt.trim().is_empty() {
            let diff = sanitize_multiline(&scope.diff_excerpt, extra_secrets);
            let fence = fence_for(&diff);
            let _ = writeln!(out, "\n**Resumo do diff:**\n");
            let _ = writeln!(out, "{fence}diff\n{diff}\n{fence}");
        }
        if !scope.suggestion.trim().is_empty() {
            let suggestion = sanitize_multiline(&scope.suggestion, extra_secrets);
            let fence = fence_for(&suggestion);
            let _ = writeln!(
                out,
                "\n**Sugestão de patch para o frontmatter do ticket:**\n"
            );
            let _ = writeln!(out, "{fence}yaml\n{suggestion}\n{fence}");
        }
    }

    let _ = writeln!(out, "\n### Consumo total\n");
    let _ = writeln!(out, "- **Turnos:** {}", totals.turns.format_pt());
    let _ = writeln!(
        out,
        "- **Tokens de entrada:** {}",
        totals.input_tokens.format_pt()
    );
    let _ = writeln!(
        out,
        "- **Tokens de saída:** {}",
        totals.output_tokens.format_pt()
    );
    let _ = writeln!(
        out,
        "- **Tokens de cache (leitura):** {}",
        totals.cache_read_tokens.format_pt()
    );
    let cost_str = totals
        .cost_usd
        .map(|c| c.format_usd())
        .unwrap_or_else(|| "N/A".to_string());
    let _ = writeln!(out, "- **Custo estimado:** {cost_str}");

    if !state.preflight.is_empty() {
        let _ = writeln!(
            out,
            "\n### Pré-teste de modelos (fora dos totais do loop)\n"
        );
        let _ = writeln!(
            out,
            "| Provider | Modelo | Método | Turnos | Tokens (In / Out / Cache) | Custo | Duração |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|");
        for probe in &state.preflight {
            let model = probe
                .model
                .as_deref()
                .map(|m| escape_table_cell(&sanitize_line(m, None, extra_secrets)))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "-".to_string());
            let method = probe.method.as_str();
            let turns = probe
                .usage
                .turns
                .map(|t| t.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_in = probe
                .usage
                .input_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_out = probe
                .usage
                .output_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_cache = probe
                .usage
                .cache_read_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let cost = probe
                .usage
                .cost_usd
                .filter(|c| c.is_finite())
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "N/A".to_string());
            let dur = format_duration_ms(probe.duration_ms);
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} / {} / {} | {} | {} |",
                probe.provider, model, method, turns, tok_in, tok_out, tok_cache, cost, dur
            );
        }
    }

    let _ = writeln!(out, "\n## Arquivos alterados\n");
    if state.files.is_empty() {
        let _ = writeln!(out, "(nenhum)");
    } else {
        for f in &state.files {
            let clean = sanitize_line(f, None, extra_secrets);
            if !clean.is_empty() {
                let _ = writeln!(out, "- `{clean}`");
            }
        }
    }

    out.push_str(&render_rework_section(state));

    let _ = writeln!(out, "\n## Linha do tempo\n");
    if state.executions.is_empty() {
        let _ = writeln!(out, "(nenhuma etapa executada)");
    } else {
        let _ = writeln!(
            out,
            "| Ciclo | Estágio | Role | Provider | Modelo | Origem | Turnos | Tokens (In / Out / Cache) | Custo | Duração | Resultado | Extensões |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|---|---|---|");
        for exec in &state.executions {
            let stage_id = escape_table_cell(&sanitize_line(&exec.stage_id, None, extra_secrets));
            let role = escape_table_cell(&sanitize_line(&exec.role, None, extra_secrets));
            let skipped = exec.outcome == "SKIPPED";
            let provider = if skipped {
                "-".to_string()
            } else {
                exec.provider
                    .map(|p| p.as_str())
                    .unwrap_or("command")
                    .to_string()
            };
            let model = if skipped {
                "-".to_string()
            } else if exec.provider.is_none() {
                exec.command
                    .as_deref()
                    .map(|c| escape_table_cell(&sanitize_line(c, Some(80), extra_secrets)))
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| "-".to_string())
            } else {
                exec.model
                    .as_deref()
                    .map(|m| escape_table_cell(&sanitize_line(m, None, extra_secrets)))
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "-".to_string())
            };
            let source = exec
                .model_source
                .map(|s| escape_table_cell(&sanitize_line(s.as_str(), None, extra_secrets)))
                .unwrap_or_else(|| "-".to_string());
            let turns = exec
                .usage
                .turns
                .map(|t| t.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_in = exec
                .usage
                .input_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_out = exec
                .usage
                .output_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let tok_cache = exec
                .usage
                .cache_read_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "N/A".to_string());
            let cost = exec
                .usage
                .cost_usd
                .filter(|c| c.is_finite())
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "N/A".to_string());
            let dur = format_duration_ms(exec.duration_ms);
            let mut outcome = if skipped {
                "SKIPPED (lazy: nenhum gatilho acionado)".to_string()
            } else {
                escape_table_cell(&sanitize_line(&exec.outcome, None, extra_secrets))
            };
            if let Some(v) = exec.verdict {
                if !outcome.contains(v.as_str()) {
                    outcome = format!("{outcome} ({v})");
                }
            }
            if let Some(err) = &exec.error {
                let clean_err = escape_table_cell(&sanitize_line(err, Some(160), extra_secrets));
                if !clean_err.is_empty() {
                    outcome = format!("{outcome}: {clean_err}");
                }
            }
            let cycle_label = match exec.gate_retry {
                Some(n) => format!("{} (g{n})", exec.cycle),
                None => exec.cycle.to_string(),
            };
            let extensions = match exec.tool_extensions.unwrap_or(0) {
                0 => "-".to_string(),
                n => format!("+{n}"),
            };
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} | {} | {} / {} / {} | {} | {} | {} | {} |",
                cycle_label,
                stage_id,
                role,
                provider,
                model,
                source,
                turns,
                tok_in,
                tok_out,
                tok_cache,
                cost,
                dur,
                outcome,
                extensions
            );
        }
    }

    let gate_retries = state
        .executions
        .iter()
        .filter(|exec| exec.gate_retry.is_some())
        .count();
    let fallbacks = state
        .executions
        .iter()
        .filter(|exec| exec.fallback_from.is_some())
        .count();
    let escalates = state
        .executions
        .iter()
        .filter(|exec| exec.escalated_from_cycle.is_some())
        .count();
    let extensions_total: u64 = state
        .executions
        .iter()
        .map(|exec| u64::from(exec.tool_extensions.unwrap_or(0)))
        .sum();
    let _ = writeln!(
        out,
        "\n- **Extensões de timeout concedidas:** {extensions_total}"
    );
    let _ = writeln!(
        out,
        "- **Retries/fallbacks:** gate_retries={gate_retries}, fallbacks={fallbacks}, escalates={escalates}"
    );
    if state.status == RunStatus::Paused {
        let reason = state
            .reason
            .as_deref()
            .map(|r| sanitize_line(r, None, extra_secrets))
            .unwrap_or_else(|| "motivo não registrado".to_string());
        let _ = writeln!(out, "- **Pausas (PAUSED):** run pausada — {reason}");
    } else {
        let _ = writeln!(out, "- **Pausas (PAUSED):** nenhuma");
    }

    let model_changes: Vec<&Execution> = state
        .executions
        .iter()
        .filter(|exec| exec.fallback_from.is_some() || exec.escalated_from_cycle.is_some())
        .collect();
    if !model_changes.is_empty() {
        let _ = writeln!(out, "\n## Trocas de modelo\n");
        for exec in model_changes {
            let stage = sanitize_line(&exec.stage_id, None, extra_secrets);
            let target_model = match (exec.provider, exec.model.as_deref()) {
                (Some(p), Some(m)) if !m.is_empty() => format!("{p}:{m}"),
                (Some(p), _) => p.as_str().to_string(),
                (None, _) => "command".to_string(),
            };
            let target_clean = sanitize_line(&target_model, None, extra_secrets);
            let mut details = Vec::new();
            if let Some(from_cycle) = exec.escalated_from_cycle {
                details.push(format!("escalate a partir do ciclo {from_cycle}"));
            }
            if let Some(prev) = exec.fallback_from.as_deref() {
                let prev_clean = sanitize_line(prev, None, extra_secrets);
                details.push(format!("fallback de `{prev_clean}`"));
            }
            let outcome = sanitize_line(&exec.outcome, None, extra_secrets);
            let _ = writeln!(
                out,
                "- Ciclo {} · `{stage}` → `{target_clean}` ({}; resultado: {outcome})",
                exec.cycle,
                details.join(", ")
            );
        }
    }

    let interrupted: Vec<&Execution> = state
        .executions
        .iter()
        .filter(|exec| exec.stop.is_some())
        .collect();
    if !interrupted.is_empty() {
        let _ = writeln!(out, "\n## Etapas interrompidas\n");
        for exec in interrupted {
            let Some(stop) = exec.stop.as_ref() else {
                continue;
            };
            let stage = sanitize_line(&exec.stage_id, None, extra_secrets);
            let outcome = sanitize_line(&exec.outcome, None, extra_secrets);
            let _ = writeln!(out, "### Etapa: {stage} ({outcome})\n");
            let last_event = stop
                .last_event
                .as_deref()
                .map(|event| sanitize_line(event, Some(64), extra_secrets))
                .filter(|event| !event.is_empty());
            match last_event {
                Some(event) => {
                    let _ = writeln!(
                        out,
                        "- **Último evento:** {event} (sem saída há {})",
                        format_duration_ms(stop.silent_ms)
                    );
                }
                None => {
                    let _ = writeln!(out, "- **Último evento:** nenhum");
                }
            }
            let _ = writeln!(
                out,
                "- **CLI ainda vivo:** {}",
                if stop.cli_alive { "sim" } else { "não" }
            );
            let tools = match stop.running_tools.as_deref() {
                None => "o CLI não informa".to_string(),
                Some(names) => {
                    let names: Vec<String> = names
                        .iter()
                        .take(10)
                        .map(|name| sanitize_line(name, Some(64), extra_secrets))
                        .filter(|name| !name.is_empty())
                        .collect();
                    if names.is_empty() {
                        "nenhuma".to_string()
                    } else {
                        names.join(", ")
                    }
                }
            };
            let _ = writeln!(out, "- **Ferramentas em execução:** {tools}");
            let _ = writeln!(
                out,
                "- **Indício:** {}",
                sanitize_line(&stop.hint(), None, extra_secrets)
            );
            if stop.limit == Some(StopLimit::ToolStall) {
                let secs = stop
                    .limit_secs
                    .map(|secs| format!(" ({secs} s)"))
                    .unwrap_or_default();
                let source = stop
                    .tool_signal
                    .as_ref()
                    .map(|signal| format!("; ferramenta vista por {}", signal.source.label_pt()))
                    .unwrap_or_default();
                let _ = writeln!(out, "- **Limite aplicado:** tool_stall_secs{secs}{source}");
            }
            let _ = writeln!(
                out,
                "- **Processos ({} de {}):**",
                stop.processes.len(),
                stop.processes_total
            );
            if stop.processes.is_empty() {
                let _ = writeln!(out, "  - nenhum");
            }
            for proc_entry in &stop.processes {
                let name = sanitize_line(&proc_entry.name, Some(64), extra_secrets);
                let after = if proc_entry.after_last_output {
                    ", depois da última saída"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "  - {name} (idade {}, CPU {}{after})",
                    format_duration_ms(proc_entry.age_ms),
                    format_duration_ms(proc_entry.cpu_ms)
                );
            }
            let _ = writeln!(out);
        }
    }

    let silent: Vec<&Execution> = state
        .executions
        .iter()
        .filter(|exec| exec.tool_silence.is_some())
        .collect();
    if !silent.is_empty() {
        let _ = writeln!(out, "\n## Silêncio longo de ferramenta\n");
        for exec in silent {
            let Some(silence) = exec.tool_silence else {
                continue;
            };
            let stage = sanitize_line(&exec.stage_id, None, extra_secrets);
            let _ = writeln!(
                out,
                "- {stage} (ciclo {}): {}; fonte: {}",
                exec.cycle,
                format_duration_ms(silence.longest_ms),
                silence.source.label_pt()
            );
        }
    }

    let mut rendered_any = false;
    for filename in artifact_names(dir) {
        let heading = format!("`{filename}`");
        if let Some(raw) = read_artifact_safe(dir, &filename) {
            let clean = sanitize_multiline(&raw, extra_secrets);
            if clean.is_empty() {
                continue;
            }
            if !rendered_any {
                let _ = writeln!(out, "\n## Artefatos e apontamentos\n");
                rendered_any = true;
            }
            let fence = fence_for(&clean);
            let _ = writeln!(out, "### {heading}\n");
            let _ = writeln!(out, "{fence}markdown");
            let _ = writeln!(out, "{clean}");
            let _ = writeln!(out, "{fence}\n");
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::state::{
        CallerInfo, Execution, FailureKind, StopDiagnostic, StopLimit, StopProcess, ToolSignal,
        ToolSilence, ToolSource, Usage, LOOP_STATE_SCHEMA_VERSION,
    };

    fn stopped_state(
        limit: Option<StopLimit>,
        limit_secs: Option<u64>,
        signal: Option<ToolSignal>,
    ) -> RunState {
        let mut state = rich_state();
        state.executions[0].outcome = "STALLED".to_string();
        state.executions[0].stop = Some(StopDiagnostic {
            last_event: Some("tool_execution_start (bash)".to_string()),
            last_output_at_ms: Some(0),
            silent_ms: 1_200_000,
            cli_alive: true,
            running_tools: Some(vec!["bash".to_string()]),
            processes: Vec::new(),
            processes_total: 0,
            limit,
            limit_secs,
            tool_signal: signal,
        });
        state
    }

    fn events() -> Option<ToolSignal> {
        Some(ToolSignal {
            source: ToolSource::Events,
            names: vec!["bash".to_string()],
        })
    }

    #[test]
    fn report_shows_the_applied_tool_limit() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let md = render_report(
            &stopped_state(Some(StopLimit::ToolStall), Some(1200), events()),
            dir,
        );
        assert!(
            md.contains("- **Limite aplicado:** tool_stall_secs (1200 s); ferramenta vista por eventos do CLI"),
            "{md}"
        );
        let indice = md.find("- **Indício:**").expect("the hint line");
        let limite = md.find("- **Limite aplicado:**").expect("the limit line");
        assert!(limite > indice, "the limit follows the hint: {md}");

        let md = render_report(
            &stopped_state(
                Some(StopLimit::ToolStall),
                Some(1200),
                Some(ToolSignal {
                    source: ToolSource::Processes,
                    names: Vec::new(),
                }),
            ),
            dir,
        );
        assert!(
            md.contains(
                "- **Limite aplicado:** tool_stall_secs (1200 s); ferramenta vista por processos do passo atual"
            ),
            "{md}"
        );

        let md = render_report(&stopped_state(Some(StopLimit::ToolStall), None, None), dir);
        assert!(
            md.contains(
                "- **Limite aplicado:** tool_stall_secs
"
            ),
            "{md}"
        );
    }

    #[test]
    fn report_lists_long_tool_silence() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut state = rich_state();
        state.executions[0].tool_silence = Some(ToolSilence {
            longest_ms: 700_000,
            source: ToolSource::Events,
        });

        let md = render_report(&state, dir);
        assert!(md.contains("## Silêncio longo de ferramenta"), "{md}");
        assert!(
            md.contains("- implement (ciclo 1): 11m 40s; fonte: eventos do CLI"),
            "{md}"
        );
        assert!(!md.contains("## Etapas interrompidas"), "{md}");
        let silencio = md.find("## Silêncio longo de ferramenta").unwrap();
        let artefatos = md.find("## Artefatos e apontamentos").unwrap_or(md.len());
        assert!(silencio < artefatos, "silence comes before the artifacts");
    }

    #[test]
    fn report_without_long_silence_is_unchanged() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let no_limit = render_report(&stopped_state(None, None, events()), dir);
        let plain_stall = render_report(&stopped_state(Some(StopLimit::Stall), None, None), dir);
        assert_eq!(no_limit, plain_stall);
        assert!(!no_limit.contains("Limite aplicado"), "{no_limit}");
        assert!(!no_limit.contains("Silêncio longo"), "{no_limit}");
    }
    use crate::loops::verdict::Verdict;
    use crate::loops::workflow::Provider;
    use tempfile::TempDir;

    #[test]
    fn report_contains_status_timeline_partial_totals_sandbox_and_redacted_text() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        std::fs::write(
            dir.join("review.md"),
            "Achado com segredo Authorization: Bearer super_secret_token_999\n\x1b[31mANSI\x1b[0m e token ghp_1234567890abcdef1234\n",
        )
        .unwrap();
        std::fs::write(dir.join("critic.md"), "Tudo corrigido.\nVERDICT: PASS\n").unwrap();

        let state = rich_state();

        let md = render_report(&state, dir);

        assert!(md.contains("PASS"));
        assert!(md.contains("worker-reviewer-critic"));
        assert!(md.contains("2/3"));
        assert!(md.contains("bwrap"));
        assert!(md.contains("rede compartilhada com o host/container"));
        assert!(md.contains("serviços em localhost e sockets abstratos compartilhados"));
        // Timeline rows
        assert!(md.contains("implement"));
        assert!(md.contains("audit"));
        assert!(md.contains("RETRY"));
        assert!(md.contains("projeto (.loops/models.toml etapa)"));
        // Partial totals
        assert!(md.contains("≥ 18.920"));
        assert!(md.contains("≥ 1.200"));
        // Redacted and sanitized
        assert!(!md.contains("super_secret_token_999"));
        assert!(!md.contains("ghp_1234567890abcdef1234"));
        assert!(!md.contains("glpat-abcdefghijklmn"));
        assert!(!md.contains('\x1b'));
        assert!(md.contains("[REDACTED]"));
        assert!(md.contains("src/a.rs"));
    }

    #[test]
    fn report_renders_preflight_and_model_source_apart_from_loop_totals() {
        let tmp = TempDir::new().unwrap();
        let state = RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261123-182500-a1b2".to_string(),
            workflow: "fast-worker-reviewer".to_string(),
            status: RunStatus::Pass,
            failure_kind: None,
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: vec![],
            preflight: vec![
                crate::loops::preflight::ProbeRecord {
                    provider: Provider::Claude,
                    model: Some("haiku".to_string()),
                    method: crate::loops::preflight::ProbeMethod::Probe,
                    usage: Usage {
                        turns: Some(1),
                        input_tokens: Some(9_000),
                        output_tokens: Some(50),
                        cache_read_tokens: Some(0),
                        cost_usd: Some(0.5000),
                    },
                    duration_ms: 2500,
                },
                crate::loops::preflight::ProbeRecord {
                    provider: Provider::Agy,
                    model: Some("gemini-4-hydrogen".to_string()),
                    method: crate::loops::preflight::ProbeMethod::Evidence,
                    usage: Usage::default(),
                    duration_ms: 0,
                },
            ],
            current_cycle: 1,
            max_cycles: 3,
            branch: Some("loop/fast-worker-reviewer-20261123-182500-a1b2".to_string()),
            base_commit: Some("deadbeef".to_string()),
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 2000,
            last_activity_at_ms: 2000,
            started_at_ms: 1000,
            finished_at_ms: Some(3000),
            executions: vec![Execution {
                cycle: 1,
                stage_id: "implement".to_string(),
                role: "worker".to_string(),
                provider: Some(Provider::Claude),
                model: Some("haiku".to_string()),
                model_source: Some(crate::loops::models::ModelSource::RunFlag),
                command: None,
                fallback_from: None,
                escalated_from_cycle: None,
                started_at_ms: 1000,
                finished_at_ms: Some(3000),
                duration_ms: 2000,
                usage: Usage {
                    turns: Some(2),
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cache_read_tokens: Some(0),
                    cost_usd: Some(0.0100),
                },
                verdict: Some(Verdict::Pass),
                outcome: "PASS".to_string(),
                error: None,
                log_file: None,
                stop: None,
                tool_silence: None,
                gate_retry: None,
                tool_extensions: None,
                confidence: None,
            }],
            files: vec![],
            summary: "ok".to_string(),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        };

        let md = render_report(&state, tmp.path());
        assert!(md.contains("Pré-teste de modelos"));
        assert!(md.contains("Método"));
        assert!(md.contains("| probe |"));
        assert!(md.contains("| evidência |"));
        assert!(md.contains("$0.5000"));
        assert!(md.contains("- **Turnos:** 2\n"));
        assert!(md.contains("- **Tokens de entrada:** 100\n"));
        assert!(md.contains("- **Custo estimado:** $0.0100\n"));
        assert!(md.contains("| --use |"));
    }

    #[test]
    fn report_lists_custom_artifacts_and_the_reviews_of_rejected_cycles() {
        let tmp = TempDir::new().unwrap();
        let write = |name: &str, text: &str| std::fs::write(tmp.path().join(name), text).unwrap();
        write("input.md", "pedido");
        write("notas.md", "nota livre");
        write("critic.md", "agora sim\nVERDICT: PASS\n");
        write("c1-critic.md", "faltou teste\nVERDICT: RETRY\n");
        write("c2-critic.md", "agora sim\nVERDICT: PASS\n");
        write("report.md", "antigo");
        write("state.json", "{}");
        std::os::unix::fs::symlink("/etc/passwd", tmp.path().join("x.md")).unwrap();
        assert_eq!(
            artifact_names(tmp.path())
                .into_iter()
                .filter(|n| n != "x.md")
                .collect::<Vec<_>>(),
            ["input.md", "critic.md", "notas.md", "c1-critic.md"]
        );
        assert!(read_artifact_safe(tmp.path(), "x.md").is_none());
    }

    #[test]
    fn report_redacts_extra_exact_secrets_in_fields_and_artifacts() {
        let tmp = TempDir::new().unwrap();
        let secret = "my-raw-opencode-key-value-777";
        std::fs::write(
            tmp.path().join("input.md"),
            format!("prompt using {secret}"),
        )
        .unwrap();
        let state = RunState {
            schema_version: 1,
            run_id: "r1".to_string(),
            workflow: "w".to_string(),
            status: RunStatus::Error,
            failure_kind: None,
            reason: Some(format!("failed with {secret}")),
            sandbox: "inherited".to_string(),
            sandbox_exposures: vec![],
            preflight: vec![],
            current_cycle: 1,
            max_cycles: 3,
            branch: None,
            base_commit: None,
            engine_pid: None,
            engine_start_ticks: None,
            caller: None,
            heartbeat_at_ms: 100,
            last_activity_at_ms: 100,
            started_at_ms: 100,
            finished_at_ms: Some(200),
            executions: vec![],
            files: vec![],
            summary: format!("summary saw {secret}"),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        };
        let md = render_report_with_secrets(&state, tmp.path(), &[secret]);
        assert!(!md.contains(secret), "secret leaked in report:\n{md}");
        assert!(md.contains("[REDACTED]"));
    }

    fn rich_state() -> RunState {
        RunState {
            schema_version: LOOP_STATE_SCHEMA_VERSION,
            run_id: "20261123-182500-a1b2".to_string(),
            workflow: "worker-reviewer-critic".to_string(),
            status: RunStatus::Pass,
            failure_kind: None,
            reason: None,
            sandbox: "bwrap".to_string(),
            sandbox_exposures: vec![
                "rede compartilhada com o host/container".to_string(),
                "serviços em localhost e sockets abstratos compartilhados".to_string(),
            ],
            preflight: vec![],
            current_cycle: 2,
            max_cycles: 3,
            branch: Some("loop/worker-reviewer-critic-20261123-182500-a1b2".to_string()),
            base_commit: Some("deadbeef".to_string()),
            engine_pid: Some(1234),
            engine_start_ticks: Some(5678),
            caller: Some(CallerInfo {
                terminal: "t1".to_string(),
                created_ms: 1000,
            }),
            heartbeat_at_ms: 5000,
            last_activity_at_ms: 5000,
            started_at_ms: 1000,
            finished_at_ms: Some(15000),
            executions: vec![
                Execution {
                    cycle: 1,
                    stage_id: "implement".to_string(),
                    role: "worker".to_string(),
                    provider: Some(Provider::Opencode),
                    model: Some("zai/glm-5.3-flash".to_string()),
                    model_source: Some(crate::loops::models::ModelSource::ProjectStage),
                    command: None,
                    fallback_from: None,
                    escalated_from_cycle: None,
                    started_at_ms: 1000,
                    finished_at_ms: Some(5000),
                    duration_ms: 4000,
                    usage: Usage {
                        turns: Some(3),
                        input_tokens: Some(18_420),
                        output_tokens: Some(500),
                        cache_read_tokens: None,
                        cost_usd: Some(0.12),
                    },
                    verdict: None,
                    outcome: "OK".to_string(),
                    error: None,
                    log_file: Some("logs/c1-01-implement.log".to_string()),
                    stop: None,
                    tool_silence: None,
                    gate_retry: None,
                    tool_extensions: None,
                    confidence: None,
                },
                Execution {
                    cycle: 1,
                    stage_id: "audit".to_string(),
                    role: "critic".to_string(),
                    provider: Some(Provider::Claude),
                    model: None,
                    model_source: None,
                    command: None,
                    fallback_from: None,
                    escalated_from_cycle: None,
                    started_at_ms: 5000,
                    finished_at_ms: Some(10000),
                    duration_ms: 5000,
                    usage: Usage {
                        turns: Some(2),
                        input_tokens: None,
                        output_tokens: Some(200),
                        cache_read_tokens: Some(1000),
                        cost_usd: None,
                    },
                    verdict: Some(Verdict::Retry),
                    outcome: "RETRY".to_string(),
                    error: None,
                    log_file: Some("logs/c1-02-audit.log".to_string()),
                    stop: None,
                    tool_silence: None,
                    gate_retry: None,
                    tool_extensions: None,
                    confidence: None,
                },
                Execution {
                    cycle: 2,
                    stage_id: "audit".to_string(),
                    role: "critic".to_string(),
                    provider: Some(Provider::Claude),
                    model: None,
                    model_source: None,
                    command: None,
                    fallback_from: None,
                    escalated_from_cycle: None,
                    started_at_ms: 10000,
                    finished_at_ms: Some(15000),
                    duration_ms: 5000,
                    usage: Usage {
                        turns: Some(1),
                        input_tokens: Some(500),
                        output_tokens: Some(100),
                        cache_read_tokens: Some(200),
                        cost_usd: Some(0.05),
                    },
                    verdict: Some(Verdict::Pass),
                    outcome: "PASS".to_string(),
                    error: None,
                    log_file: Some("logs/c2-03-audit.log".to_string()),
                    stop: None,
                    tool_silence: None,
                    gate_retry: None,
                    tool_extensions: None,
                    confidence: None,
                },
            ],
            files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            summary: "Tudo corrigido com token glpat-abcdefghijklmn".to_string(),
            active_stage: None,
            resumed_from: None,
            routing_notices: Vec::new(),
            rework: Default::default(),
            scope_violation: None,
            rejected_trees: Vec::new(),
        }
    }

    #[test]
    fn report_flags_unsandboxed_runs() {
        let tmp = TempDir::new().unwrap();
        let mut state = rich_state();
        state.sandbox = "none".to_string();
        let md = render_report(&state, tmp.path());
        assert!(
            md.contains(
                "- **Sandbox:** **SEM SANDBOX** (`none`): o agente rodou com o HOME, a rede e os poderes do seu usuário"
            ),
            "{md}"
        );
    }

    #[test]
    fn report_lists_interrupted_stages() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut state = rich_state();

        let md = render_report(&state, dir);
        assert!(!md.contains("Etapas interrompidas"), "{md}");

        state.executions[0].outcome = "STALLED".to_string();
        state.executions[0].stop = Some(StopDiagnostic {
            last_event: Some("tool_execution_update (bash)".to_string()),
            last_output_at_ms: Some(4_000),
            silent_ms: 1_500,
            cli_alive: true,
            running_tools: Some(vec!["bash".to_string(), "read".to_string()]),
            processes: vec![
                StopProcess {
                    name: "early_tool.sh".to_string(),
                    age_ms: 900,
                    cpu_ms: 0,
                    after_last_output: false,
                },
                StopProcess {
                    name: "late | `x`\ny".to_string(),
                    age_ms: 200,
                    cpu_ms: 10,
                    after_last_output: true,
                },
            ],
            processes_total: 5,
            limit: None,
            limit_secs: None,
            tool_signal: None,
        });

        let md = render_report(&state, dir);
        assert!(md.contains("## Etapas interrompidas"), "{md}");
        assert!(md.contains("### Etapa: implement (STALLED)"), "{md}");
        assert!(
            md.contains("- **Último evento:** tool_execution_update (bash) (sem saída há 1.5s)"),
            "{md}"
        );
        assert!(md.contains("- **CLI ainda vivo:** sim"), "{md}");
        assert!(
            md.contains("- **Ferramentas em execução:** bash, read"),
            "{md}"
        );
        assert!(
            md.contains("- **Indício:** ferramenta em execução: bash, read"),
            "{md}"
        );
        assert!(md.contains("- **Processos (2 de 5):**"), "{md}");
        assert!(
            md.contains("early_tool.sh (idade 900ms, CPU 0ms)"),
            "an old process must not be flagged as new: {md}"
        );
        assert!(
            md.contains("late | `x` y (idade 200ms, CPU 10ms, depois da última saída)"),
            "a hostile name must stay on one line and keep its text: {md}"
        );
        // The name is reported without code spans, so a stray backtick cannot break the section.
        assert!(!md.contains("**Processos (2 de 5):**\n  - `late"), "{md}");
    }

    #[test]
    fn report_includes_log_and_txt_artifacts_command_timeline_and_model_changes() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("gate.log"), "ok\n").unwrap();
        std::fs::write(dir.join("c1-gate.log"), "ok\n").unwrap();
        std::fs::write(dir.join("c1-notes.txt"), "nota ciclo 1\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "nota atual\n").unwrap();
        std::fs::write(dir.join("report.md"), "ignorar\n").unwrap();

        let mut state = rich_state();
        state.executions[1].fallback_from = Some("opencode:zai/glm-5.3-flash".to_string());
        state.executions[2].escalated_from_cycle = Some(2);
        state.executions[2].model = Some("claude-sonnet-5-5".to_string());
        state.executions.push(Execution {
            cycle: 2,
            stage_id: "gate".to_string(),
            role: "command".to_string(),
            provider: None,
            model: None,
            model_source: None,
            command: Some("game/tools/validate.sh --fast".to_string()),
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 15_000,
            finished_at_ms: Some(16_000),
            duration_ms: 1_000,
            usage: Usage::default(),
            verdict: None,
            outcome: "PASS".to_string(),
            error: None,
            log_file: Some("logs/c2-04-gate.log".to_string()),
            stop: None,
            tool_silence: None,
            gate_retry: None,
            tool_extensions: None,
            confidence: None,
        });

        let md = render_report(&state, dir);
        assert!(md.contains("### `gate.log`"), "{md}");
        assert!(
            !md.contains("### `c1-gate.log`"),
            "identical cycle log copy should be deduplicated: {md}"
        );
        assert!(md.contains("### `notes.txt`"), "{md}");
        assert!(md.contains("### `c1-notes.txt`"), "{md}");
        assert!(
            md.contains("| 2 | `gate` | command | command | game/tools/validate.sh --fast |"),
            "{md}"
        );
        assert!(md.contains("## Trocas de modelo"), "{md}");
        assert!(
            md.contains("fallback de `opencode:zai/glm-5.3-flash`"),
            "{md}"
        );
        assert!(md.contains("escalate a partir do ciclo 2"), "{md}");

        // Without any model changes, the section is omitted.
        let clean = rich_state();
        let clean_md = render_report(&clean, dir);
        assert!(!clean_md.contains("## Trocas de modelo"), "{clean_md}");
    }

    #[test]
    fn report_renders_gate_retry_timeline_and_orders_and_dedups_gate_artifacts() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("input.md"), "tarefa\n").unwrap();
        std::fs::write(dir.join("gate.log"), "pass\n").unwrap();
        std::fs::write(dir.join("c1-g1-gate.log"), "erro 1\n").unwrap();
        std::fs::write(dir.join("c1-g2-gate.log"), "erro 2\n").unwrap();
        std::fs::write(dir.join("c1-g10-gate.log"), "erro 10\n").unwrap();
        // Identical to current `gate.log` -> should be deduplicated.
        std::fs::write(dir.join("c1-gate.log"), "pass\n").unwrap();
        std::fs::write(dir.join("c1-review.md"), "reprovado\n").unwrap();

        let mut state = rich_state();
        state.executions[0].gate_retry = Some(1);
        state.executions.push(Execution {
            cycle: 1,
            stage_id: "gate".to_string(),
            role: "command".to_string(),
            provider: None,
            model: None,
            model_source: None,
            command: Some("cargo test".to_string()),
            fallback_from: None,
            escalated_from_cycle: None,
            started_at_ms: 1_500,
            finished_at_ms: Some(2_000),
            duration_ms: 500,
            usage: Usage::default(),
            verdict: None,
            outcome: "FAIL".to_string(),
            error: Some("comando retornou código 1".to_string()),
            log_file: Some("logs/c1-g2-gate.log".to_string()),
            stop: None,
            tool_silence: None,
            gate_retry: Some(2),
            tool_extensions: None,
            confidence: None,
        });

        let md = render_report(&state, dir);
        assert!(md.contains("| 1 (g1) | `implement` |"), "{md}");
        assert!(
            md.contains("| 1 (g2) | `gate` | command | command | cargo test |"),
            "{md}"
        );

        let names = artifact_names(dir);
        assert_eq!(
            names,
            vec![
                "input.md",
                "gate.log",
                "c1-g1-gate.log",
                "c1-g2-gate.log",
                "c1-g10-gate.log",
                "c1-review.md",
            ]
        );
    }

    #[test]
    fn report_renders_rework_timeline_extensions_and_pauses() {
        let tmp = TempDir::new().unwrap();
        let mut state = rich_state();
        state.status = RunStatus::Paused;
        state.failure_kind = Some(FailureKind::Infra);
        state.reason = Some("sem espaço em disco".to_string());
        state.executions[0].tool_extensions = Some(2);
        state.rework = crate::loops::state::ReworkMetrics {
            command_stage_reruns: 4,
            cache_hits: 5,
            cache_misses: 2,
            cold_builds: 1,
            cycle_retries: 3,
            resume_chain_depth: 2,
        };

        let md = render_report(&state, tmp.path());
        assert!(md.contains("## Trabalho refeito"), "{md}");
        assert!(
            md.contains("**Etapas `command`/gate reexecutadas:** 4"),
            "{md}"
        );
        assert!(
            md.contains("**Cache:** 5 hit(s), 2 miss(es), 1 build(s) a frio"),
            "{md}"
        );
        assert!(md.contains("**Retries de ciclo:** 3"), "{md}");
        assert!(
            md.contains("**Profundidade da cadeia de resume:** 2"),
            "{md}"
        );
        assert!(md.contains("| Resultado | Extensões |"), "{md}");
        assert!(md.contains("| +2 |"), "{md}");
        assert!(
            md.contains("**Extensões de timeout concedidas:** 2"),
            "{md}"
        );
        assert!(
            md.contains("**Pausas (PAUSED):** run pausada — sem espaço em disco"),
            "{md}"
        );
    }

    #[test]
    fn report_renders_resumed_from_only_when_present() {
        let tmp = TempDir::new().unwrap();
        let mut state = rich_state();
        state.resumed_from = None;
        let md_none = render_report(&state, tmp.path());
        assert!(
            !md_none.contains("Retomado de:"),
            "Retomado de: should be omitted when resumed_from is None:\n{md_none}"
        );

        state.resumed_from = Some("20261123-180000-prev".to_string());
        let md_some = render_report(&state, tmp.path());
        assert!(
            md_some.contains(
                "- **Run ID:** `20261123-182500-a1b2`\n- **Retomado de:** `20261123-180000-prev`\n"
            ),
            "Retomado de: should appear right after Run ID:\n{md_some}"
        );
    }

    #[test]
    fn report_renders_failure_kind_only_when_the_run_did_not_pass() {
        let tmp = TempDir::new().unwrap();
        let mut state = rich_state();
        let pass = render_report(&state, tmp.path());
        assert!(!pass.contains("failure_kind"), "{pass}");

        state.status = RunStatus::Escalate;
        state.failure_kind = Some(FailureKind::ReviewRejected);
        let md = render_report(&state, tmp.path());
        assert!(
            md.contains("- **Tipo de falha (`failure_kind`):** `review_rejected`"),
            "{md}"
        );

        state.failure_kind = Some(FailureKind::NoProgress);
        let md_no_prog = render_report(&state, tmp.path());
        assert!(
            md_no_prog.contains("- **Tipo de falha (`failure_kind`):** `no_progress`"),
            "{md_no_prog}"
        );

        state.failure_kind = Some(FailureKind::BudgetExceeded);
        let md_budget = render_report(&state, tmp.path());
        assert!(
            md_budget.contains("- **Tipo de falha (`failure_kind`):** `budget_exceeded`"),
            "{md_budget}"
        );
    }

    #[test]
    fn report_renders_scope_violation_stat_diff_and_frontmatter_patch() {
        use crate::loops::state::ScopeViolationDetail;
        let tmp = TempDir::new().unwrap();
        let mut state = rich_state();
        state.status = RunStatus::Escalate;
        state.failure_kind = Some(FailureKind::ScopeViolation);
        state.scope_violation = Some(ScopeViolationDetail {
            stage_id: "implement".to_string(),
            allowed: vec!["src/**".to_string()],
            violations: vec!["Cargo.toml".to_string(), "web/app.js".to_string()],
            stat: " Cargo.toml | 2 +-\n web/app.js | 4 ++--\n 2 files changed".to_string(),
            diff_excerpt: "diff --git a/Cargo.toml b/Cargo.toml\n+serde = \"1\"".to_string(),
            suggestion: "files:\n  - src/**\n  - Cargo.toml\n  - web/app.js\n".to_string(),
        });
        let md = render_report(&state, tmp.path());
        assert!(md.contains("### Violação de escopo"), "{md}");
        assert!(md.contains("`Cargo.toml`"), "{md}");
        assert!(md.contains("**Diffstat dos arquivos excedentes:**"), "{md}");
        assert!(md.contains("2 files changed"), "{md}");
        assert!(md.contains("**Resumo do diff:**"), "{md}");
        assert!(md.contains("diff --git a/Cargo.toml"), "{md}");
        assert!(
            md.contains("**Sugestão de patch para o frontmatter do ticket:**"),
            "{md}"
        );
        assert!(md.contains("  - web/app.js"), "{md}");
    }
}
