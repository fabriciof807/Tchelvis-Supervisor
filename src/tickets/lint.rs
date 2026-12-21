//! Pre-flight validation for tickets: scope conflicts, broken graph edges and workflows
//! that do not exist yet. Runs before a campaign spends tokens.

use crate::loops::engine::patterns_may_overlap;
use crate::loops::routing::suggest_workflow_for_ticket;
use crate::loops::workflow::{is_valid_slug, PRESET_WORKFLOWS};
use crate::orch::store::OrchStore;
use crate::tickets::{detect_ticket_cycles, TicketRecord};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    Error,
    Warning,
}

impl LintSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintIssue {
    pub severity: LintSeverity,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tickets: Vec<String>,
}

impl LintIssue {
    fn error(code: &str, message: String, tickets: Vec<String>) -> Self {
        Self {
            severity: LintSeverity::Error,
            code: code.to_string(),
            message,
            tickets,
        }
    }

    fn warning(code: &str, message: String, tickets: Vec<String>) -> Self {
        Self {
            severity: LintSeverity::Warning,
            code: code.to_string(),
            message,
            tickets,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    pub ok: bool,
    pub tickets_scanned: usize,
    pub errors: Vec<LintIssue>,
    pub warnings: Vec<LintIssue>,
}

impl Default for LintReport {
    fn default() -> Self {
        Self {
            ok: true,
            tickets_scanned: 0,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

impl LintReport {
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    fn push(&mut self, issue: LintIssue) {
        match issue.severity {
            LintSeverity::Error => self.errors.push(issue),
            LintSeverity::Warning => self.warnings.push(issue),
        }
        self.ok = self.errors.is_empty();
    }
}

pub struct LintOptions<'a> {
    pub repo_root: &'a Path,
    /// Global workflow directory (`~/.config/tchelvis/loops/workflows`).
    pub global_workflows_dir: Option<&'a Path>,
    /// When present, advisory workflow suggestions are computed from persisted history.
    pub suggestions: Option<(&'a OrchStore, &'a str)>,
}

impl<'a> LintOptions<'a> {
    pub fn new(repo_root: &'a Path) -> Self {
        Self {
            repo_root,
            global_workflows_dir: None,
            suggestions: None,
        }
    }
}

fn workflow_exists(name: &str, repo_root: &Path, global_workflows_dir: Option<&Path>) -> bool {
    use crate::loops::layout::{regular_file_exists_nofollow, LoopsRoots};

    if !is_valid_slug(name, 48) {
        return false;
    }
    let file = format!("{name}.toml");
    let roots = LoopsRoots::for_repo(repo_root);
    for root in roots.lookup_roots() {
        // `.loops/workflows` is the legacy layout still found in existing repositories.
        if regular_file_exists_nofollow(root, &[".loops", "loops"], &file)
            || regular_file_exists_nofollow(root, &[".loops", "workflows"], &file)
        {
            return true;
        }
    }
    if global_workflows_dir.is_some_and(|dir| dir.join(&file).is_file()) {
        return true;
    }
    PRESET_WORKFLOWS.iter().any(|(preset, _)| *preset == name)
}

fn depends_transitively(start: &str, target: &str, by_id: &BTreeMap<String, TicketRecord>) -> bool {
    if start == target {
        return true;
    }
    let mut seen = BTreeSet::new();
    let mut stack = vec![start.to_string()];
    while let Some(id) = stack.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(ticket) = by_id.get(&id) else {
            continue;
        };
        for dep in &ticket.blocked_by {
            if dep == target {
                return true;
            }
            stack.push(dep.clone());
        }
    }
    false
}

fn tickets_are_parallel(
    a: &TicketRecord,
    b: &TicketRecord,
    by_id: &BTreeMap<String, TicketRecord>,
) -> bool {
    !depends_transitively(&a.id, &b.id, by_id) && !depends_transitively(&b.id, &a.id, by_id)
}

fn first_overlapping_patterns(a: &TicketRecord, b: &TicketRecord) -> Option<(String, String)> {
    for left in &a.files {
        for right in &b.files {
            if patterns_may_overlap(left, right) {
                return Some((left.clone(), right.clone()));
            }
        }
    }
    None
}

/// Validates the selected tickets using all repository tickets to resolve dependency IDs.
pub fn lint_tickets(
    targets: &[TicketRecord],
    all_tickets: &[TicketRecord],
    options: &LintOptions<'_>,
) -> Result<LintReport> {
    let by_id: BTreeMap<String, TicketRecord> = all_tickets
        .iter()
        .map(|ticket| (ticket.id.clone(), ticket.clone()))
        .collect();
    let mut sorted: Vec<&TicketRecord> = targets.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let mut report = LintReport {
        tickets_scanned: sorted.len(),
        ..Default::default()
    };

    // 1. blocked_by references that do not exist.
    for ticket in &sorted {
        for dep in &ticket.blocked_by {
            if !by_id.contains_key(dep) {
                report.push(LintIssue::error(
                    "missing_dependency",
                    format!(
                        "ticket '{}' depende de '{}', que não existe em orch.db",
                        ticket.id, dep
                    ),
                    vec![ticket.id.clone(), dep.clone()],
                ));
            }
        }
    }

    // 2. Cycles in the dependency graph.
    let owned: Vec<TicketRecord> = sorted.iter().map(|ticket| (*ticket).clone()).collect();
    for cycle in detect_ticket_cycles(&owned) {
        let mut seen = BTreeSet::new();
        let unique: Vec<String> = cycle
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        report.push(LintIssue::error(
            "dependency_cycle",
            format!("ciclo no grafo `blocked_by`: {}", cycle.join(" -> ")),
            unique,
        ));
    }

    // 3. Parallel tickets whose `files:` patterns may touch the same path.
    let mut reported_pairs = BTreeSet::new();
    for i in 0..sorted.len() {
        for j in (i + 1)..sorted.len() {
            let a = sorted[i];
            let b = sorted[j];
            if a.files.is_empty() || b.files.is_empty() {
                continue;
            }
            if !tickets_are_parallel(a, b, &by_id) {
                continue;
            }
            if let Some((left, right)) = first_overlapping_patterns(a, b) {
                let pair = if a.id <= b.id {
                    (a.id.clone(), b.id.clone())
                } else {
                    (b.id.clone(), a.id.clone())
                };
                if !reported_pairs.insert(pair.clone()) {
                    continue;
                }
                report.push(LintIssue::error(
                    "parallel_files",
                    format!(
                        "tickets paralelos '{}' e '{}' podem editar o mesmo caminho (`{}` × `{}`)",
                        a.id, b.id, left, right
                    ),
                    vec![a.id.clone(), b.id.clone()],
                ));
            }
        }
    }

    // 4. Workflow definitions that cannot be resolved.
    for ticket in &sorted {
        let Some(workflow) = ticket.workflow.as_deref().filter(|w| !w.trim().is_empty()) else {
            continue;
        };
        if !workflow_exists(workflow, options.repo_root, options.global_workflows_dir) {
            report.push(LintIssue::error(
                "missing_workflow",
                format!(
                    "ticket '{}' aponta para o workflow '{}', inexistente em `.loops/loops/` ou nos presets",
                    ticket.id, workflow
                ),
                vec![ticket.id.clone()],
            ));
        }
    }

    // 5. Advisory workflow suggestions are warnings and never fail the lint.
    if let Some((store, project_root)) = options.suggestions {
        for ticket in &sorted {
            if let Some(message) = suggest_workflow_for_ticket(ticket, store, project_root)? {
                report.push(LintIssue::warning(
                    "workflow_suggestion",
                    message,
                    vec![ticket.id.clone()],
                ));
            }
        }
    }

    report.ok = report.errors.is_empty();
    Ok(report)
}

pub fn render_lint_text(report: &LintReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Tickets analisados: {}", report.tickets_scanned);
    for issue in report.errors.iter().chain(report.warnings.iter()) {
        let _ = writeln!(
            out,
            "{} [{}] {}",
            issue.severity.as_str().to_uppercase(),
            issue.code,
            issue.message
        );
    }
    if report.errors.is_empty() && report.warnings.is_empty() {
        let _ = writeln!(out, "Nenhum problema encontrado.");
    } else {
        let _ = writeln!(
            out,
            "Resumo: {} erro(s), {} aviso(s).",
            report.errors.len(),
            report.warnings.len()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tickets::TicketStatus;

    fn ticket(
        id: &str,
        files: &[&str],
        blocked_by: &[&str],
        workflow: Option<&str>,
    ) -> TicketRecord {
        TicketRecord {
            id: id.to_string(),
            repo_root: "/repo".to_string(),
            feature: "f".to_string(),
            title: id.to_string(),
            status: TicketStatus::Ready,
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            files: files.iter().map(|s| s.to_string()).collect(),
            workflow: workflow.map(|s| s.to_string()),
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: None,
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn run(targets: &[TicketRecord], all: &[TicketRecord]) -> LintReport {
        lint_tickets(targets, all, &LintOptions::new(Path::new("/repo"))).unwrap()
    }

    #[test]
    fn parallel_scope_conflicts_are_errors_but_dependent_tickets_are_allowed() {
        let a = ticket("f/01", &["src/**"], &[], None);
        let b = ticket("f/02", &["src/ui/mod_hud.rs"], &[], None);
        let report = run(&[a.clone(), b.clone()], &[a.clone(), b.clone()]);
        assert!(report.has_errors());
        assert_eq!(report.errors[0].code, "parallel_files");

        let b_dep = ticket("f/02", &["src/ui/mod_hud.rs"], &["f/01"], None);
        let report = run(&[a.clone(), b_dep.clone()], &[a, b_dep]);
        assert!(!report.has_errors(), "{:?}", report.errors);
    }

    #[test]
    fn missing_dependency_and_cycles_are_errors() {
        let a = ticket("f/01", &[], &["f/99"], None);
        let b = ticket("f/02", &[], &["f/03"], None);
        let c = ticket("f/03", &[], &["f/02"], None);
        let report = run(&[a.clone(), b.clone(), c.clone()], &[a, b, c]);
        assert!(report.errors.iter().any(|i| i.code == "missing_dependency"));
        assert!(report.errors.iter().any(|i| i.code == "dependency_cycle"));
    }

    #[test]
    fn unknown_workflow_is_an_error_and_presets_are_valid() {
        let missing = ticket("f/01", &[], &[], Some("does-not-exist"));
        let missing_slice = std::slice::from_ref(&missing);
        let report = run(missing_slice, missing_slice);
        assert!(report.errors.iter().any(|i| i.code == "missing_workflow"));

        let preset = ticket("f/02", &[], &[], Some(PRESET_WORKFLOWS[0].0));
        let preset_slice = std::slice::from_ref(&preset);
        let report = run(preset_slice, preset_slice);
        assert!(!report.has_errors(), "{:?}", report.errors);
    }

    #[test]
    fn project_workflow_file_is_accepted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join(".loops/loops");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("custom.toml"), "name = \"custom\"\n").unwrap();
        let t = ticket("f/01", &[], &[], Some("custom"));
        let slice = std::slice::from_ref(&t);
        let report = lint_tickets(slice, slice, &LintOptions::new(tmp.path())).unwrap();
        assert!(!report.has_errors(), "{:?}", report.errors);
    }

    #[test]
    fn linked_worktree_inherits_workflows_from_main_repo_in_lint() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&main).unwrap();
        let run_git = |dir: &Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            for (k, _) in std::env::vars_os() {
                if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
                    cmd.env_remove(&k);
                }
            }
            let st = cmd
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&main, &["init", "-b", "main"]);
        std::fs::write(main.join("README.md"), "hi\n").unwrap();
        run_git(&main, &["add", "README.md"]);
        run_git(&main, &["commit", "-m", "init"]);
        run_git(
            &main,
            &["worktree", "add", "-b", "wt", wt.to_str().unwrap()],
        );

        std::fs::create_dir_all(main.join(".loops/loops")).unwrap();
        std::fs::create_dir_all(main.join(".loops/workflows")).unwrap();
        std::fs::write(
            main.join(".loops/loops/custom-main.toml"),
            "name = \"custom-main\"\n",
        )
        .unwrap();
        std::fs::write(
            main.join(".loops/workflows/legacy-main.toml"),
            "name = \"legacy-main\"\n",
        )
        .unwrap();

        let t1 = ticket("f/01", &[], &[], Some("custom-main"));
        let t2 = ticket("f/02", &[], &[], Some("legacy-main"));
        let all = vec![t1, t2];
        let report = lint_tickets(&all, &all, &LintOptions::new(&wt)).unwrap();
        assert!(!report.has_errors(), "{:?}", report.errors);
    }

    #[test]
    fn warnings_alone_keep_the_report_ok() {
        let mut report = LintReport::default();
        report.push(LintIssue::warning(
            "workflow_suggestion",
            "considere simplificar".to_string(),
            vec!["f/01".to_string()],
        ));
        assert!(report.ok);
        assert!(!report.has_errors());
        assert!(render_lint_text(&report).contains("WARNING"));
    }
}
