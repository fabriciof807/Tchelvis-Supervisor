//! Project (repository) model for the board tabs. Pure logic: no database or
//! terminal access, only path handling and a few `is_dir` checks.

use crate::orch::store::LoopRunRecord;
use crate::tickets::TicketRecord;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProjectKey {
    General,
    /// Canonical repository path.
    Repo(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub key: ProjectKey,
    pub label: String,
}

/// Everything that belongs to one project, before the board applies its
/// per-project display limits.
#[derive(Debug, Clone, Default)]
pub struct ProjectItems {
    pub tickets: Vec<TicketRecord>,
    /// Runs without a linked ticket, in the order they were given.
    pub standalone_runs: Vec<LoopRunRecord>,
}

/// Drops `.` and trailing separators and resolves `..` lexically.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonical path when it exists, lexically normalized otherwise.
pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

/// `<repo>/.loops/runs/<id>` -> `Repo(<repo>)`; anything else -> `General`.
pub fn project_of_run(dir: &str) -> ProjectKey {
    if dir.trim().is_empty() {
        return ProjectKey::General;
    }
    let norm = lexical_normalize(Path::new(dir));
    let repo = norm
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "runs"))
        .and_then(Path::parent)
        .filter(|p| p.file_name().is_some_and(|n| n == ".loops"))
        .and_then(Path::parent);
    match repo {
        Some(r) if !r.as_os_str().is_empty() => ProjectKey::Repo(canonical_or_normalized(r)),
        _ => ProjectKey::General,
    }
}

/// `""` -> `General`; a path -> `Repo(path)`.
pub fn project_of_ticket(repo_root: &str) -> ProjectKey {
    if repo_root.trim().is_empty() {
        ProjectKey::General
    } else {
        ProjectKey::Repo(canonical_or_normalized(Path::new(repo_root)))
    }
}

/// Tabs in display order: current repo first, the others alphabetical,
/// `General` last. A repo that is gone from disk is kept (marked with `?`)
/// when tickets or runs still point at it, and dropped when it only came from
/// the configuration.
pub fn discover_projects(
    current: &Path,
    ticket_roots: &[String],
    run_dirs: &[String],
    configured: &[PathBuf],
) -> Vec<Project> {
    let current = canonical_or_normalized(current);
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for root in ticket_roots {
        if let ProjectKey::Repo(p) = project_of_ticket(root) {
            repos.insert(p);
        }
    }
    for dir in run_dirs {
        if let ProjectKey::Repo(p) = project_of_run(dir) {
            repos.insert(p);
        }
    }
    let mut existing_configured: BTreeSet<PathBuf> = BTreeSet::new();
    for path in configured {
        let canon = canonical_or_normalized(path);
        if canon.is_dir() {
            existing_configured.insert(canon);
        }
    }
    repos.extend(existing_configured);
    repos.remove(&current);

    let mut others: Vec<PathBuf> = repos.into_iter().collect();
    others.sort_by(|a, b| {
        base_name(a)
            .to_lowercase()
            .cmp(&base_name(b).to_lowercase())
            .then_with(|| a.cmp(b))
    });

    let mut ordered = Vec::with_capacity(others.len() + 1);
    ordered.push(current);
    ordered.extend(others);

    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in &ordered {
        *name_counts.entry(base_name(p)).or_default() += 1;
    }
    let mut projects: Vec<Project> = ordered
        .into_iter()
        .map(|p| {
            let name = base_name(&p);
            let mut label = if name_counts[&name] > 1 {
                disambiguated_name(&p)
            } else {
                name
            };
            if !p.is_dir() {
                label.push('?');
            }
            Project {
                key: ProjectKey::Repo(p),
                label,
            }
        })
        .collect();
    projects.push(Project {
        key: ProjectKey::General,
        label: "General".to_string(),
    });
    projects
}

fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

fn disambiguated_name(path: &Path) -> String {
    match path.parent().and_then(Path::file_name) {
        Some(parent) => format!("{}/{}", parent.to_string_lossy(), base_name(path)),
        None => base_name(path),
    }
}

/// Splits tickets and unlinked runs by project. A run is "linked" when any
/// ticket (of any project) points at it through `active_loop_run_id`; linked
/// runs show up through their ticket, never as standalone runs. Runs listed in
/// `workflow_linked` (steps of workflow runs) are excluded the same way.
pub fn group_by_project(
    tickets: &[TicketRecord],
    runs: &[LoopRunRecord],
    workflow_linked: &BTreeSet<String>,
) -> BTreeMap<ProjectKey, ProjectItems> {
    let linked: BTreeSet<&str> = tickets
        .iter()
        .filter_map(|t| t.active_loop_run_id.as_deref())
        .chain(workflow_linked.iter().map(String::as_str))
        .collect();
    let mut groups: BTreeMap<ProjectKey, ProjectItems> = BTreeMap::new();
    for t in tickets {
        groups
            .entry(project_of_ticket(&t.repo_root))
            .or_default()
            .tickets
            .push(t.clone());
    }
    for r in runs {
        if linked.contains(r.run_id.as_str()) {
            continue;
        }
        groups
            .entry(project_of_run(&r.dir))
            .or_default()
            .standalone_runs
            .push(r.clone());
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tickets::TicketStatus;
    use std::fs;

    fn ticket(id: &str, repo_root: &str, run: Option<&str>) -> TicketRecord {
        TicketRecord {
            id: id.to_string(),
            repo_root: repo_root.to_string(),
            feature: "general".to_string(),
            title: id.to_string(),
            status: TicketStatus::Ready,
            blocked_by: vec![],
            files: vec![],
            workflow: None,
            gate_cmds: vec![],
            domain: vec![],
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: run.map(str::to_string),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn run(id: &str, dir: &str) -> LoopRunRecord {
        LoopRunRecord {
            run_id: id.to_string(),
            workflow: "w".to_string(),
            dir: dir.to_string(),
            status: "PASS".to_string(),
            caller_terminal: None,
            caller_created_ms: None,
            engine_pid: None,
            engine_start_ticks: None,
            orch_run_id: None,
            notify_state: "none".to_string(),
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn repo(p: &Path) -> ProjectKey {
        ProjectKey::Repo(p.to_path_buf())
    }

    #[test]
    fn project_of_run_derives_repo_and_normalizes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap().join("repo");
        fs::create_dir_all(root.join(".loops/runs/r-1")).unwrap();
        let r = root.to_string_lossy().to_string();
        assert_eq!(project_of_run(&format!("{r}/.loops/runs/r-1")), repo(&root));
        assert_eq!(
            project_of_run(&format!("{r}/.loops/runs/r-1/")),
            repo(&root)
        );
        assert_eq!(
            project_of_run(&format!("{r}/sub/../.loops/./runs/r-1")),
            repo(&root)
        );
        // Not in the <repo>/.loops/runs/<id> layout.
        assert_eq!(project_of_run("/somewhere/else/r-1"), ProjectKey::General);
        assert_eq!(
            project_of_run(&format!("{r}/.loops/r-1")),
            ProjectKey::General
        );
        assert_eq!(project_of_run(""), ProjectKey::General);
        assert_eq!(project_of_run(".loops/runs/r-1"), ProjectKey::General);
    }

    #[test]
    fn project_of_ticket_maps_empty_to_general() {
        assert_eq!(project_of_ticket(""), ProjectKey::General);
        assert_eq!(project_of_ticket("  "), ProjectKey::General);
        assert_eq!(
            project_of_ticket("/no/such/repo/"),
            repo(Path::new("/no/such/repo"))
        );
    }

    #[test]
    fn discover_projects_dedups_orders_and_marks_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let current = base.join("zeta");
        let alpha = base.join("alpha");
        let beta = base.join("beta");
        let gone = base.join("gone");
        let cfg_only = base.join("cfg");
        for d in [&current, &alpha, &beta, &cfg_only] {
            fs::create_dir_all(d).unwrap();
        }
        let s = |p: &Path| p.to_string_lossy().to_string();
        let projects = discover_projects(
            &current,
            &[s(&beta), s(&beta), String::new(), s(&gone)],
            &[format!("{}/.loops/runs/r-1", s(&alpha))],
            &[cfg_only.clone(), base.join("missing-config-only")],
        );
        let labels: Vec<&str> = projects.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["zeta", "alpha", "beta", "cfg", "gone?", "General"]
        );
        assert_eq!(projects[0].key, repo(&current));
        assert_eq!(projects.last().unwrap().key, ProjectKey::General);
    }

    #[test]
    fn discover_projects_always_has_current_and_general() {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let projects = discover_projects(&base, &[], &[], &[]);
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].key, repo(&base));
        assert_eq!(projects[1].key, ProjectKey::General);
    }

    #[test]
    fn discover_projects_disambiguates_colliding_names() {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let a = base.join("a/app");
        let b = base.join("b/app");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let projects = discover_projects(&a, &[b.to_string_lossy().to_string()], &[], &[]);
        assert_eq!(projects[0].label, "a/app");
        assert_eq!(projects[1].label, "b/app");
    }

    #[test]
    fn grouping_splits_by_project_and_loses_nothing() {
        let tickets = vec![
            ticket("a/1", "/repos/a", None),
            ticket("b/1", "/repos/b", None),
            ticket("legacy", "", None),
            // feature `general` with a repo_root stays in the repo.
            ticket("general/x", "/repos/a", Some("r-linked")),
        ];
        let runs = vec![
            run("r-a", "/repos/a/.loops/runs/r-a"),
            run("r-b", "/repos/b/.loops/runs/r-b"),
            run("r-odd", "/elsewhere/r-odd"),
            // linked to a ticket of repo a, though its dir is in repo b.
            run("r-linked", "/repos/b/.loops/runs/r-linked"),
        ];
        let groups = group_by_project(&tickets, &runs, &BTreeSet::new());
        let ids = |k: &ProjectKey| -> (Vec<String>, Vec<String>) {
            let g = &groups[k];
            (
                g.tickets.iter().map(|t| t.id.clone()).collect(),
                g.standalone_runs.iter().map(|r| r.run_id.clone()).collect(),
            )
        };
        assert_eq!(
            ids(&repo(Path::new("/repos/a"))),
            (
                vec!["a/1".to_string(), "general/x".to_string()],
                vec!["r-a".to_string()]
            )
        );
        assert_eq!(
            ids(&repo(Path::new("/repos/b"))),
            (vec!["b/1".to_string()], vec!["r-b".to_string()])
        );
        assert_eq!(
            ids(&ProjectKey::General),
            (vec!["legacy".to_string()], vec!["r-odd".to_string()])
        );
        // Nothing disappears: every ticket, plus every run that no ticket links.
        let total: usize = groups
            .values()
            .map(|g| g.tickets.len() + g.standalone_runs.len())
            .sum();
        assert_eq!(total, tickets.len() + runs.len() - 1);
    }
}
