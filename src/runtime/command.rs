use crate::model::AgentLifecycle;
use crate::runtime::model::{Capabilities, Pane, RuntimeError, RuntimeInfo, SpawnRequest};
use crate::runtime::profiles::{IdFrom, OperationSpec, ParseMode, RuntimeProfile, StepSpec};
use crate::runtime::{BoxFuture, Multiplexer};
use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub struct TemplateVars<'a> {
    pub id: Option<&'a str>,
    pub text: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub name: Option<&'a str>,
    pub lines: Option<usize>,
    pub argv: &'a [String],
    pub step_outputs: Vec<String>,
}

fn resolve_placeholder(key: &str, vars: &TemplateVars<'_>) -> Option<String> {
    match key {
        "id" => Some(vars.id.unwrap_or("").to_string()),
        "text" => Some(vars.text.unwrap_or("").to_string()),
        "cwd" => Some(vars.cwd.unwrap_or("").to_string()),
        "name" => Some(vars.name.unwrap_or("").to_string()),
        "lines" => Some(vars.lines.map(|n| n.to_string()).unwrap_or_default()),
        _ => {
            if let Some(rest) = key.strip_prefix("step") {
                if let Ok(idx) = rest.parse::<usize>() {
                    return Some(
                        vars.step_outputs
                            .get(idx)
                            .map(String::as_str)
                            .unwrap_or("")
                            .to_string(),
                    );
                }
            }
            None
        }
    }
}

/// Single-pass placeholder expansion so substituted values (e.g. `{text}`) are never
/// re-scanned for `{...}` tokens, and unrecognized tokens like tmux's `#{pane_id}` are preserved.
fn expand_str(template: &str, vars: &TemplateVars<'_>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let key = &after_open[..close];
            if let Some(val) = resolve_placeholder(key, vars) {
                out.push_str(&val);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

pub fn expand_args(template: &[String], vars: &TemplateVars<'_>) -> Vec<String> {
    let mut out = Vec::with_capacity(template.len() + vars.argv.len());
    for item in template {
        if item == "{argv...}" {
            out.extend(vars.argv.iter().cloned());
        } else {
            out.push(expand_str(item, vars));
        }
    }
    out
}

pub fn expand_stdin(template: &str, vars: &TemplateVars<'_>) -> String {
    expand_str(template, vars)
}

fn json_pointer<'a>(val: &'a Value, ptr: &str) -> Option<&'a Value> {
    if ptr.is_empty() {
        return Some(val);
    }
    if ptr.starts_with('/') {
        val.pointer(ptr)
    } else {
        let normalized = format!("/{ptr}");
        val.pointer(&normalized)
    }
}

fn value_as_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn value_as_u32(val: &Value) -> Option<u32> {
    match val {
        Value::Number(n) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn value_as_i32(val: &Value) -> Option<i32> {
    match val {
        Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()),
        Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    }
}

fn value_as_bool(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn non_empty_string(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn tail_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 || text.is_empty() {
        return String::new();
    }
    let has_trailing_nl = text.ends_with('\n');
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.to_string();
    }
    let start = lines.len() - max_lines;
    let mut out = lines[start..].join("\n");
    if has_trailing_nl {
        out.push('\n');
    }
    out
}

fn collect_json_items<'a>(root: &'a Value, paths: &[&str]) -> Result<Vec<&'a Value>> {
    if paths.is_empty() || (paths.len() == 1 && paths[0].is_empty()) {
        let arr = root
            .as_array()
            .ok_or_else(|| anyhow!("expected JSON array for pane list"))?;
        return Ok(arr.iter().collect());
    }

    if paths.len() == 1 && !paths[0].contains('*') {
        let ptr = paths[0];
        let items_val = json_pointer(root, ptr)
            .ok_or_else(|| anyhow!("JSON pointer '{ptr}' not found in command output"))?;
        let arr = items_val
            .as_array()
            .ok_or_else(|| anyhow!("expected JSON array for pane list"))?;
        return Ok(arr.iter().collect());
    }

    let mut collected = Vec::new();
    for raw_path in paths {
        if raw_path.is_empty() {
            if let Some(arr) = root.as_array() {
                collected.extend(arr.iter());
            }
            continue;
        }
        let trimmed = raw_path.trim_start_matches('/');
        if trimmed.is_empty() {
            if let Some(arr) = root.as_array() {
                collected.extend(arr.iter());
            }
            continue;
        }

        let mut current: Vec<&'a Value> = vec![root];
        for seg in trimmed.split('/') {
            let mut next = Vec::new();
            if seg == "*" {
                for node in current {
                    if let Some(arr) = node.as_array() {
                        next.extend(arr.iter());
                    }
                }
            } else {
                let key = seg.replace("~1", "/").replace("~0", "~");
                for node in current {
                    match node {
                        Value::Object(map) => {
                            if let Some(val) = map.get(&key) {
                                next.push(val);
                            }
                        }
                        Value::Array(arr) => {
                            if let Ok(idx) = key.parse::<usize>() {
                                if let Some(val) = arr.get(idx) {
                                    next.push(val);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            current = next;
            if current.is_empty() {
                break;
            }
        }

        for node in current {
            match node {
                Value::Array(arr) => collected.extend(arr.iter()),
                Value::Object(_) => collected.push(node),
                _ => {}
            }
        }
    }

    Ok(collected)
}

pub fn parse_json_panes(
    stdout: &str,
    items_paths: &[&str],
    fields: &BTreeMap<String, String>,
) -> Result<Vec<Pane>> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let root: Value =
        serde_json::from_str(trimmed).context("failed to parse command stdout as JSON")?;
    let items = collect_json_items(&root, items_paths)?;

    let mut panes = Vec::with_capacity(items.len());
    let mut seen_ids = HashSet::with_capacity(items.len());
    for item in items {
        let mut pane = Pane::default();
        let mut is_dead = false;
        for (field, ptr) in fields {
            let Some(val) = json_pointer(item, ptr) else {
                continue;
            };
            match field.as_str() {
                "id" => pane.id = value_as_string(val).unwrap_or_default().trim().to_string(),
                "name" => pane.name = non_empty_string(value_as_string(val)),
                "cwd" => pane.cwd = value_as_string(val).unwrap_or_default(),
                "pid" => pane.pid = value_as_u32(val),
                "dead" => is_dead = value_as_bool(val).unwrap_or(false),
                "dead_status" | "exit_code" => pane.exit_code = value_as_i32(val),
                "command" | "foreground_name" => {
                    pane.foreground_name = non_empty_string(value_as_string(val));
                }
                "parent" => pane.parent = non_empty_string(value_as_string(val)),
                "argv" => {
                    if let Some(items) = val.as_array() {
                        pane.argv = items.iter().filter_map(value_as_string).collect();
                    }
                }
                _ => {}
            }
        }
        if is_dead {
            pane.state_raw = "finished".to_string();
            pane.lifecycle = AgentLifecycle::Finished {
                exit_code: pane.exit_code,
                finished_ms: None,
                reason: None,
            };
        }
        if !pane.id.is_empty() && seen_ids.insert(pane.id.clone()) {
            panes.push(pane);
        }
    }
    Ok(panes)
}

pub fn parse_lines_panes(stdout: &str, sep: &str, columns: &[String]) -> Result<Vec<Pane>> {
    let mut panes = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = if sep.is_empty() {
            vec![line]
        } else {
            line.split(sep).collect()
        };

        let mut pane = Pane::default();
        let mut is_dead = false;
        let mut dead_status: Option<i32> = None;

        for (col, raw_val) in columns.iter().zip(parts.iter()) {
            let val = raw_val.trim();
            match col.as_str() {
                "id" => pane.id = val.to_string(),
                "name" => pane.name = (!val.is_empty()).then(|| val.to_string()),
                "cwd" => pane.cwd = val.to_string(),
                "pid" => pane.pid = val.parse::<u32>().ok(),
                "dead" => {
                    is_dead = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                "dead_status" | "exit_code" => dead_status = val.parse::<i32>().ok(),
                "command" | "foreground_name" => {
                    pane.foreground_name = (!val.is_empty()).then(|| val.to_string());
                }
                "parent" => pane.parent = (!val.is_empty()).then(|| val.to_string()),
                _ => {}
            }
        }

        if is_dead {
            pane.state_raw = "finished".to_string();
            pane.exit_code = dead_status;
            pane.lifecycle = AgentLifecycle::Finished {
                exit_code: dead_status,
                finished_ms: None,
                reason: None,
            };
        } else if dead_status.is_some() {
            pane.exit_code = dead_status;
        }

        if !pane.id.is_empty() {
            panes.push(pane);
        }
    }
    Ok(panes)
}

pub struct CommandRuntime {
    profile: RuntimeProfile,
    not_found_res: Vec<Regex>,
    server_down_res: Vec<Regex>,
}

impl CommandRuntime {
    pub fn new(profile: RuntimeProfile) -> Result<Self> {
        let not_found_res = profile
            .not_found_patterns
            .iter()
            .map(|p| Regex::new(p).with_context(|| format!("invalid not_found regex '{p}'")))
            .collect::<Result<Vec<_>>>()?;
        let server_down_res = profile
            .server_down_patterns
            .iter()
            .map(|p| Regex::new(p).with_context(|| format!("invalid server_down regex '{p}'")))
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            profile,
            not_found_res,
            server_down_res,
        })
    }

    pub fn with_prefix(mut self, prefix: Vec<String>) -> Self {
        self.profile.prefix = prefix;
        self
    }

    pub fn profile(&self) -> &RuntimeProfile {
        &self.profile
    }

    pub fn classify_stderr(
        &self,
        program: &str,
        status: ExitStatus,
        stderr: &str,
    ) -> RuntimeError {
        let trimmed = stderr.trim();
        for re in &self.server_down_res {
            if re.is_match(stderr) {
                return RuntimeError::ServerDown(if trimmed.is_empty() {
                    format!("'{program}' exited with {status}")
                } else {
                    trimmed.to_string()
                });
            }
        }
        for re in &self.not_found_res {
            if re.is_match(stderr) {
                return RuntimeError::NotFound(if trimmed.is_empty() {
                    format!("'{program}' exited with {status}")
                } else {
                    trimmed.to_string()
                });
            }
        }
        RuntimeError::Other(anyhow!(
            "command '{}' exited with {}{}",
            program,
            status,
            if trimmed.is_empty() {
                String::new()
            } else {
                format!(": {trimmed}")
            }
        ))
    }

    async fn run_step(
        &self,
        step: &StepSpec,
        vars: &TemplateVars<'_>,
    ) -> Result<String, RuntimeError> {
        let expanded = expand_args(&step.cmd, vars);
        let mut argv = Vec::with_capacity(self.profile.prefix.len() + expanded.len());
        argv.extend(self.profile.prefix.iter().cloned());
        if !self.profile.prefix.is_empty()
            && expanded.first() == self.profile.prefix.first()
        {
            argv.extend(expanded.into_iter().skip(1));
        } else {
            argv.extend(expanded);
        }

        if argv.is_empty() {
            return Err(RuntimeError::Other(anyhow!(
                "empty command in runtime profile '{}'",
                self.profile.name
            )));
        }

        let program = argv[0].clone();
        let mut cmd = Command::new(&program);
        cmd.args(&argv[1..]);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        if step.stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd.spawn().map_err(|err| {
            RuntimeError::Other(anyhow!("failed to spawn '{}': {err}", program))
        })?;

        if let Some(stdin_tmpl) = &step.stdin {
            let stdin_data = expand_stdin(stdin_tmpl, vars);
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(stdin_data.as_bytes()).await.map_err(|err| {
                    RuntimeError::Other(anyhow!("failed writing stdin to '{}': {err}", program))
                })?;
                stdin.shutdown().await.map_err(|err| {
                    RuntimeError::Other(anyhow!("failed closing stdin of '{}': {err}", program))
                })?;
            }
        }

        let timeout = Duration::from_millis(self.profile.timeout_ms);
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                RuntimeError::Timeout(format!(
                    "command '{}' timed out after {}ms",
                    program, self.profile.timeout_ms
                ))
            })?
            .map_err(|err| {
                RuntimeError::Other(anyhow!("failed waiting on '{}': {err}", program))
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

        if !output.status.success() {
            return Err(self.classify_stderr(&program, output.status, &stderr));
        }

        Ok(stdout)
    }

    async fn run_steps<'a>(
        &self,
        steps: &[StepSpec],
        mut vars: TemplateVars<'a>,
    ) -> Result<Vec<String>, RuntimeError> {
        if steps.is_empty() {
            return Err(RuntimeError::Other(anyhow!(
                "operation has no steps in runtime profile '{}'",
                self.profile.name
            )));
        }
        let mut raw_outputs = Vec::with_capacity(steps.len());
        for step in steps {
            let stdout = self.run_step(step, &vars).await?;
            vars.step_outputs.push(stdout.trim().to_string());
            raw_outputs.push(stdout);
        }
        Ok(raw_outputs)
    }

    async fn run_operation<'a>(
        &self,
        op: &OperationSpec,
        vars: TemplateVars<'a>,
    ) -> Result<String, RuntimeError> {
        let outputs = self.run_steps(&op.steps, vars).await?;
        Ok(outputs.into_iter().last().unwrap_or_default())
    }

    fn extract_spawn_id(&self, first_stdout: &str) -> Result<String, RuntimeError> {
        let id = match &self.profile.spawn.id_from {
            IdFrom::StdoutTrim => first_stdout.trim().to_string(),
            IdFrom::Json(spec) => {
                let val: Value = serde_json::from_str(first_stdout.trim()).map_err(|err| {
                    RuntimeError::Other(anyhow!("failed to parse spawn stdout as JSON: {err}"))
                })?;
                let mut found = None;
                for ptr in spec.split('|').map(str::trim).filter(|p| !p.is_empty()) {
                    if let Some(target) = json_pointer(&val, ptr) {
                        if let Some(candidate) = value_as_string(target)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                        {
                            found = Some(candidate);
                            break;
                        }
                    }
                }
                found.ok_or_else(|| {
                    RuntimeError::Other(anyhow!(
                        "spawn id_from pointer '{spec}' not found in stdout"
                    ))
                })?
            }
        };
        if id.is_empty() {
            return Err(RuntimeError::Other(anyhow!(
                "spawn command did not produce a pane id"
            )));
        }
        Ok(id)
    }
}

impl Multiplexer for CommandRuntime {
    fn backend_name(&self) -> &str {
        "command"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn probe(&self) -> BoxFuture<'_, Result<RuntimeInfo, RuntimeError>> {
        Box::pin(async move {
            let version = if let Some(probe_op) = &self.profile.probe {
                self.run_operation(probe_op, TemplateVars::default())
                    .await?
                    .trim()
                    .to_string()
            } else if !self.profile.prefix.is_empty() {
                let step = StepSpec {
                    cmd: vec!["--version".to_string()],
                    ..Default::default()
                };
                self.run_step(&step, &TemplateVars::default())
                    .await?
                    .trim()
                    .to_string()
            } else {
                let _ = self
                    .run_operation(&self.profile.list, TemplateVars::default())
                    .await?;
                "unknown".to_string()
            };

            Ok(RuntimeInfo {
                backend: self.profile.name.clone(),
                version,
                experimental: self.profile.experimental,
            })
        })
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Pane>, RuntimeError>> {
        Box::pin(async move {
            let outputs = self
                .run_steps(&self.profile.list.steps, TemplateVars::default())
                .await?;
            let last_step = self
                .profile
                .list
                .steps
                .last()
                .ok_or_else(|| RuntimeError::Other(anyhow!("list operation has no steps")))?;
            let stdout = outputs.last().map(String::as_str).unwrap_or("");

            match last_step.parse {
                ParseMode::Json => {
                    let paths = last_step
                        .items
                        .as_ref()
                        .map(|p| p.as_paths())
                        .unwrap_or_default();
                    parse_json_panes(stdout, &paths, &last_step.fields).map_err(RuntimeError::Other)
                }
                ParseMode::Lines => parse_lines_panes(
                    stdout,
                    last_step.sep.as_deref().unwrap_or("\t"),
                    &last_step.columns,
                )
                .map_err(RuntimeError::Other),
                ParseMode::None => Err(RuntimeError::Other(anyhow!(
                    "list step in profile '{}' has parse = \"none\"",
                    self.profile.name
                ))),
            }
        })
    }

    fn read_tail<'a>(
        &'a self,
        id: &'a str,
        lines: usize,
    ) -> BoxFuture<'a, Result<String, RuntimeError>> {
        Box::pin(async move {
            let vars = TemplateVars {
                id: Some(id),
                lines: Some(lines),
                ..Default::default()
            };
            let out = self.run_operation(&self.profile.read, vars).await?;
            let uses_lines = self.profile.read.steps.iter().any(|step| {
                step.cmd.iter().any(|a| a.contains("{lines}"))
                    || step.stdin.as_deref().is_some_and(|s| s.contains("{lines}"))
            });
            if lines > 0 && !uses_lines {
                Ok(tail_lines(&out, lines))
            } else {
                Ok(out)
            }
        })
    }

    fn send_text<'a>(
        &'a self,
        id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            let vars = TemplateVars {
                id: Some(id),
                text: Some(text),
                ..Default::default()
            };
            let _ = self.run_operation(&self.profile.send, vars).await?;
            Ok(())
        })
    }

    fn spawn(&self, req: SpawnRequest) -> BoxFuture<'_, Result<Pane, RuntimeError>> {
        Box::pin(async move {
            let cwd_str = req.cwd.to_string_lossy().into_owned();
            let name_str = req.name.clone().unwrap_or_else(|| "agent".to_string());
            let vars = TemplateVars {
                cwd: Some(&cwd_str),
                name: Some(&name_str),
                argv: &req.argv,
                ..Default::default()
            };
            let outputs = self.run_steps(&self.profile.spawn.steps, vars).await?;
            let first_stdout = outputs.first().map(String::as_str).unwrap_or("");
            let id = self.extract_spawn_id(first_stdout)?;

            if let Ok(pane) = self.get(&id).await {
                return Ok(pane);
            }

            Ok(Pane {
                id,
                name: req.name,
                cwd: cwd_str,
                argv: req.argv,
                parent: req.parent,
                lifecycle: AgentLifecycle::Live,
                ..Default::default()
            })
        })
    }

    fn close<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            let vars = TemplateVars {
                id: Some(id),
                ..Default::default()
            };
            let _ = self.run_operation(&self.profile.close, vars).await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::profiles::load_profile;

    #[test]
    fn expand_args_handles_argv_and_prevents_double_expansion() {
        let template = vec![
            "new-window".to_string(),
            "-n".to_string(),
            "{name}".to_string(),
            "-F".to_string(),
            "#{pane_id}".to_string(),
            "-t".to_string(),
            "{step0}".to_string(),
            "--".to_string(),
            "{argv...}".to_string(),
        ];
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo $(whoami); {id}".to_string(),
        ];
        let vars = TemplateVars {
            id: Some("%99"),
            name: Some("{id}-worker"),
            argv: &argv,
            step_outputs: vec!["%42".to_string()],
            ..Default::default()
        };

        let expanded = expand_args(&template, &vars);
        assert_eq!(
            expanded,
            vec![
                "new-window",
                "-n",
                "{id}-worker",
                "-F",
                "#{pane_id}",
                "-t",
                "%42",
                "--",
                "sh",
                "-c",
                "echo $(whoami); {id}",
            ]
        );
    }

    #[test]
    fn expand_args_empty_argv_expands_to_zero_args() {
        let template = vec!["spawn".to_string(), "--".to_string(), "{argv...}".to_string()];
        let vars = TemplateVars::default();
        assert_eq!(expand_args(&template, &vars), vec!["spawn", "--"]);
    }

    #[test]
    fn expand_stdin_preserves_shell_metacharacters() {
        let vars = TemplateVars {
            text: Some("hello; rm -rf / && `id` $(echo hi)\n"),
            ..Default::default()
        };
        assert_eq!(
            expand_stdin("{text}", &vars),
            "hello; rm -rf / && `id` $(echo hi)\n"
        );
    }

    #[test]
    fn parse_lines_panes_parses_live_and_dead_tmux_rows() {
        let stdout = "\
%1\tworker-1\t/tmp/repo\t1234\t0\t\tclaude\n\
%2\tworker-2\t/tmp/repo\t5678\t1\t42\tbash\n";
        let columns = vec![
            "id".to_string(),
            "name".to_string(),
            "cwd".to_string(),
            "pid".to_string(),
            "dead".to_string(),
            "dead_status".to_string(),
            "command".to_string(),
        ];

        let panes = parse_lines_panes(stdout, "\t", &columns).expect("parse lines");
        assert_eq!(panes.len(), 2);

        assert_eq!(panes[0].id, "%1");
        assert_eq!(panes[0].name.as_deref(), Some("worker-1"));
        assert_eq!(panes[0].cwd, "/tmp/repo");
        assert_eq!(panes[0].pid, Some(1234));
        assert_eq!(panes[0].lifecycle, AgentLifecycle::Live);
        assert_eq!(panes[0].foreground_name.as_deref(), Some("claude"));

        assert_eq!(panes[1].id, "%2");
        assert_eq!(panes[1].state_raw, "finished");
        assert_eq!(panes[1].exit_code, Some(42));
        assert_eq!(
            panes[1].lifecycle,
            AgentLifecycle::Finished {
                exit_code: Some(42),
                finished_ms: None,
                reason: None,
            }
        );
    }

    #[test]
    fn parse_json_panes_parses_items_and_fields() {
        let stdout = r#"{
            "panes": [
                {"id": "p1", "name": "alpha", "cwd": "/work", "pid": 100, "command": "codex", "dead": false},
                {"id": "p2", "name": "", "cwd": "/work2", "pid": 200, "command": "sh", "dead": true, "exit_code": 1}
            ]
        }"#;
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), "/id".to_string());
        fields.insert("name".to_string(), "/name".to_string());
        fields.insert("cwd".to_string(), "/cwd".to_string());
        fields.insert("pid".to_string(), "/pid".to_string());
        fields.insert("command".to_string(), "/command".to_string());
        fields.insert("dead".to_string(), "/dead".to_string());
        fields.insert("exit_code".to_string(), "/exit_code".to_string());

        let panes = parse_json_panes(stdout, &["/panes"], &fields).expect("parse json");
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].id, "p1");
        assert_eq!(panes[0].name.as_deref(), Some("alpha"));
        assert_eq!(panes[0].pid, Some(100));
        assert_eq!(panes[0].lifecycle, AgentLifecycle::Live);

        assert_eq!(panes[1].id, "p2");
        assert_eq!(panes[1].name, None);
        assert_eq!(
            panes[1].lifecycle,
            AgentLifecycle::Finished {
                exit_code: Some(1),
                finished_ms: None,
                reason: None,
            }
        );
    }

    #[test]
    fn classify_stderr_maps_server_down_not_found_and_other() {
        use std::os::unix::process::ExitStatusExt;

        let profile = load_profile("tmux", None).expect("tmux profile");
        let rt = CommandRuntime::new(profile).expect("CommandRuntime");
        let status = ExitStatus::from_raw(256);

        let err_down = rt.classify_stderr(
            "tmux",
            status,
            "no server running on /tmp/tmux-1000/default\n",
        );
        assert!(err_down.is_server_down(), "got {err_down:?}");

        let err_nf = rt.classify_stderr("tmux", status, "can't find pane: %999\n");
        assert!(err_nf.is_not_found(), "got {err_nf:?}");

        let err_other = rt.classify_stderr("tmux", status, "some unexpected error\n");
        assert!(matches!(err_other, RuntimeError::Other(_)));
    }

    #[test]
    fn parse_json_panes_supports_nested_tern_ls_schema_and_dedup() {
        let stdout = r#"{
            "sessions": [
                {
                    "id": 1,
                    "name": "main",
                    "tabs": [
                        {
                            "id": 10,
                            "blocks": [
                                {"id": 25769803802, "title": "coord", "cwd": "/repo", "program": "claude", "exited": false, "live": true, "focused": true},
                                {"id": 25769803803, "title": "worker", "cwd": "/repo/wt", "program": "codex", "exited": true, "live": false, "focused": false}
                            ]
                        }
                    ]
                }
            ],
            "detached": [
                {"id": 25769803803, "title": "dup-worker", "cwd": "/repo/wt", "program": "codex", "exited": true},
                {"id": 25769803804, "title": "orphaned", "cwd": "/tmp", "program": "bash", "exited": false}
            ]
        }"#;

        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), "/id".to_string());
        fields.insert("name".to_string(), "/title".to_string());
        fields.insert("cwd".to_string(), "/cwd".to_string());
        fields.insert("command".to_string(), "/program".to_string());
        fields.insert("dead".to_string(), "/exited".to_string());

        let panes = parse_json_panes(
            stdout,
            &["/sessions/*/tabs/*/blocks", "/detached"],
            &fields,
        )
        .expect("parse nested tern ls");
        assert_eq!(panes.len(), 3);
        assert_eq!(panes[0].id, "25769803802");
        assert_eq!(panes[0].name.as_deref(), Some("coord"));
        assert_eq!(panes[0].foreground_name.as_deref(), Some("claude"));
        assert_eq!(panes[0].lifecycle, AgentLifecycle::Live);

        assert_eq!(panes[1].id, "25769803803");
        assert_eq!(panes[1].name.as_deref(), Some("worker"));
        assert!(panes[1].is_finished());

        assert_eq!(panes[2].id, "25769803804");
        assert_eq!(panes[2].name.as_deref(), Some("orphaned"));

        // Missing detached array should still work cleanly.
        let minimal = r#"{"sessions":[{"tabs":[{"blocks":[{"id":1,"title":"only","cwd":"/","program":"sh","exited":false}]}]}]}"#;
        let panes2 = parse_json_panes(
            minimal,
            &["/sessions/*/tabs/*/blocks", "/detached"],
            &fields,
        )
        .expect("parse without detached");
        assert_eq!(panes2.len(), 1);
        assert_eq!(panes2[0].id, "1");
    }

    #[test]
    fn extract_spawn_id_supports_fallback_json_pointers() {
        let mut profile = load_profile("tern", None).expect("tern profile");
        profile.spawn.id_from = IdFrom::Json("/block_id|/block/id|/block|/id".to_string());
        let rt = CommandRuntime::new(profile).expect("CommandRuntime");

        assert_eq!(
            rt.extract_spawn_id(r#"{"session_id":1,"block_id":25769803802}"#)
                .unwrap(),
            "25769803802"
        );
        assert_eq!(
            rt.extract_spawn_id(r#"{"block":{"id":99}}"#).unwrap(),
            "99"
        );
        assert_eq!(rt.extract_spawn_id(r#"{"block":42}"#).unwrap(), "42");
        assert_eq!(rt.extract_spawn_id(r#"{"id":"b7"}"#).unwrap(), "b7");
        assert!(rt.extract_spawn_id(r#"{"other":1}"#).is_err());
    }

    #[test]
    fn tail_lines_trims_to_requested_count() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
        assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb\n");
        assert_eq!(tail_lines("", 5), "");
    }
}
