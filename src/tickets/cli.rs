use crate::config::CockpitPaths;
use crate::loops::config::{
    effective_clean_on_merge, load_project_loops_config, parse_loops_config, RetentionConfig,
};
use crate::loops::disk::clean_run_state_after_merge;
use crate::orch::store::OrchStore;
use crate::tickets::lint::{lint_tickets, render_lint_text, LintOptions};
use crate::tickets::markdown::{
    materialize_ticket_file, sha256_hex, sync_repo_tickets, update_ticket_frontmatter_file,
};
use crate::tickets::{TicketPatch, TicketRecord, TicketStatus};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

#[derive(Debug, Subcommand)]
pub enum TicketCommands {
    /// List tickets in orch.db (scoped to current repo unless --all-repos)
    List {
        /// Filter by feature name
        #[arg(long)]
        feature: Option<String>,
        /// Filter by status (backlog, ready, running, needs_decision, merged, done, failed, cancelled)
        #[arg(long)]
        status: Option<String>,
        /// Include tickets from all repositories
        #[arg(long)]
        all_repos: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show details of a single ticket
    Show {
        /// Ticket ID (e.g., ui/01 or T-010)
        id: String,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a ticket in orch.db (and optionally materialize .loops/tickets/<feature>/NN-<slug>.md)
    Create {
        /// Short imperative title
        #[arg(long)]
        title: String,
        /// Ticket ID (e.g., 01 or ui/01; auto-generated if omitted)
        #[arg(long)]
        id: Option<String>,
        /// Feature/group name
        #[arg(long)]
        feature: Option<String>,
        /// Initial status (default: ready)
        #[arg(long)]
        status: Option<String>,
        /// Dependency ticket IDs (repeatable)
        #[arg(long = "blocked-by")]
        blocked_by: Vec<String>,
        /// Files owned by this ticket (repeatable)
        #[arg(long = "file")]
        files: Vec<String>,
        /// Loop (definition in .loops/loops/) to run
        #[arg(long = "loop", visible_alias = "workflow")]
        workflow: Option<String>,
        /// Targeted gate commands to inject into loop gate stage (repeatable)
        #[arg(long = "gate-cmd")]
        gate_cmds: Vec<String>,
        /// Markdown briefing body
        #[arg(long)]
        body: Option<String>,
        /// Priority label (e.g., low, normal, high)
        #[arg(long)]
        priority: Option<String>,
        /// Materialize a canonical .loops/tickets/<feature>/<slug>.md file
        #[arg(long)]
        materialize: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Update a ticket in orch.db (syncs macro status transitions to frontmatter when source_path exists)
    Update {
        /// Ticket ID
        id: String,
        /// New title
        #[arg(long)]
        title: Option<String>,
        /// New status
        #[arg(long)]
        status: Option<String>,
        /// Replace blocked_by dependencies (repeatable)
        #[arg(long = "blocked-by")]
        blocked_by: Option<Vec<String>>,
        /// Loop (definition in .loops/loops/) to run
        #[arg(long = "loop", visible_alias = "workflow")]
        workflow: Option<String>,
        /// Set summary_md
        #[arg(long)]
        summary: Option<String>,
        /// Set active_loop_run_id
        #[arg(long)]
        run_id: Option<String>,
        /// Always write status/run_id back to source_path frontmatter if present
        #[arg(long)]
        write_frontmatter: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Scan .loops/tickets/, .tickets/, and legacy tickets/T-*.md into orch.db
    Sync {
        /// Repository root path (defaults to current git repo or cwd)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Validate ticket scope, dependency graph and workflows before running
    Lint {
        /// Filter by feature name
        #[arg(long)]
        feature: Option<String>,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a ticket from orch.db
    Delete {
        /// Ticket ID
        id: String,
    },
    /// Run one-time migration from ~/.local/state/tchelvis/daily_tasks.json into orch.db
    MigrateLegacy {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
}

fn load_retention_config(paths: &CockpitPaths) -> RetentionConfig {
    let cfg_path = paths.config_dir.join("loops.toml");
    fs::read_to_string(cfg_path)
        .ok()
        .and_then(|raw| parse_loops_config(&raw).ok())
        .map(|cfg| cfg.retention)
        .unwrap_or_default()
}

/// With `[retention].clean_on_merge = true`, marking a ticket `merged` removes the linked
/// run's workspace and overlays while its history stays in `orch.db`.
fn clean_run_state_on_merge(
    store: &OrchStore,
    paths: &CockpitPaths,
    ticket: &TicketRecord,
    now_ms: i64,
) {
    let Some(run_id) = ticket.active_loop_run_id.as_deref() else {
        return;
    };
    let global = load_retention_config(paths);
    let project_cfg = (!ticket.repo_root.is_empty())
        .then(|| Path::new(&ticket.repo_root))
        .and_then(|root| load_project_loops_config(root).ok().flatten());
    if !effective_clean_on_merge(&global, project_cfg.as_ref()) {
        return;
    }
    let run = match store.get_loop(run_id) {
        Ok(Some(run)) => run,
        Ok(None) => return,
        Err(err) => {
            eprintln!("aviso: falha ao ler a execução '{run_id}' para limpeza pós-merge: {err:#}");
            return;
        }
    };
    if run.status != "PASS" {
        return;
    }
    match clean_run_state_after_merge(&paths.state_dir, run_id) {
        Ok(Some(freed)) => {
            let _ = store.mark_loop_cleaned(run_id, now_ms);
            eprintln!(
                "Limpeza pós-merge: workspace da execução {run_id} removido ({})",
                crate::loops::disk::format_bytes_human(freed)
            );
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("aviso: falha na limpeza pós-merge da execução '{run_id}': {err:#}");
        }
    }
}

fn resolve_repo_root(explicit: Option<&PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.exists() {
            bail!("repository path does not exist: {}", p.display());
        }
        return Ok(fs::canonicalize(p).unwrap_or_else(|_| p.clone()));
    }
    if let Ok(out) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(&s);
                return Ok(fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }
    let cwd = std::env::current_dir().context("failed determining current working directory")?;
    Ok(fs::canonicalize(&cwd).unwrap_or(cwd))
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn execute_ticket_command(cmd: TicketCommands, paths: &CockpitPaths) -> Result<()> {
    let store = OrchStore::open(&paths.orch_db_file())?;
    let now_ms = unix_now_ms();
    let legacy_path = paths.state_dir.join("daily_tasks.json");

    match cmd {
        TicketCommands::List {
            feature,
            status,
            all_repos,
            json,
        } => {
            let _ = store.migrate_legacy_daily_tasks(&legacy_path, now_ms)?;
            let status_filter = match status.as_deref() {
                Some(s) => Some(TicketStatus::from_str(s)?),
                None => None,
            };
            let repo_filter = if all_repos {
                None
            } else {
                Some(resolve_repo_root(None)?.to_string_lossy().to_string())
            };
            let mut tickets =
                store.list_tickets(repo_filter.as_deref(), feature.as_deref(), status_filter)?;
            if !all_repos {
                // Also include migrated legacy tickets (repo_root == "") if no repo filter excluded them explicitly
                let mut legacy = store.list_tickets(Some(""), feature.as_deref(), status_filter)?;
                for t in legacy.drain(..) {
                    if !tickets.iter().any(|x| x.id == t.id) {
                        tickets.push(t);
                    }
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&tickets)?);
            } else if tickets.is_empty() {
                println!("No tickets found.");
            } else {
                for t in &tickets {
                    let deps = if t.blocked_by.is_empty() {
                        String::new()
                    } else {
                        format!(" [blocked_by: {}]", t.blocked_by.join(", "))
                    };
                    let wf = t
                        .workflow
                        .as_deref()
                        .map(|w| format!(" ({w})"))
                        .unwrap_or_default();
                    println!(
                        "[{:<14}] {}{}{} — {}",
                        t.status.as_str(),
                        t.id,
                        wf,
                        deps,
                        t.title
                    );
                }
            }
            Ok(())
        }
        TicketCommands::Show { id, json } => {
            let Some(t) = store.get_ticket(&id)? else {
                bail!("ticket '{}' not found", id);
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&t)?);
            } else {
                println!("ID:         {}", t.id);
                println!("Title:      {}", t.title);
                println!("Status:     {}", t.status.as_str());
                if !t.feature.is_empty() {
                    println!("Feature:    {}", t.feature);
                }
                if !t.blocked_by.is_empty() {
                    println!("Blocked by: {}", t.blocked_by.join(", "));
                }
                if !t.files.is_empty() {
                    println!("Files:      {}", t.files.join(", "));
                }
                if let Some(wf) = &t.workflow {
                    println!("Workflow:   {wf}");
                }
                if !t.gate_cmds.is_empty() {
                    println!("Gate cmds:  {}", t.gate_cmds.join(" ; "));
                }
                if let Some(run_id) = &t.active_loop_run_id {
                    println!("Loop run:   {run_id}");
                }
                if let Some(src) = &t.source_path {
                    println!("Source:     {src}");
                }
                if !t.briefing_md.trim().is_empty() {
                    println!("\n{}", t.briefing_md.trim_end());
                }
            }
            Ok(())
        }
        TicketCommands::Create {
            title,
            id,
            feature,
            status,
            blocked_by,
            files,
            workflow,
            gate_cmds,
            body,
            priority,
            materialize,
            json,
        } => {
            let repo_root = resolve_repo_root(None)?;
            let feature_str = feature.unwrap_or_default();
            let raw_id = id.unwrap_or_else(|| format!("t-{}", now_ms % 1_000_000));
            let resolved_id = if !feature_str.is_empty() && !raw_id.contains('/') {
                format!("{feature_str}/{raw_id}")
            } else {
                raw_id
            };
            let resolved_deps: Vec<String> = blocked_by
                .into_iter()
                .map(|d| {
                    if !feature_str.is_empty() && !d.contains('/') {
                        format!("{feature_str}/{d}")
                    } else {
                        d
                    }
                })
                .collect();
            let parsed_status = match status.as_deref() {
                Some(s) => TicketStatus::from_str(s)?,
                None => TicketStatus::Ready,
            };

            let mut record = TicketRecord {
                id: resolved_id,
                repo_root: repo_root.to_string_lossy().to_string(),
                feature: feature_str,
                title,
                status: parsed_status,
                blocked_by: resolved_deps,
                files,
                workflow,
                gate_cmds,
                domain: Vec::new(),
                priority: priority.unwrap_or_else(|| "normal".to_string()),
                source_path: None,
                content_hash: None,
                briefing_md: body.unwrap_or_default(),
                active_loop_run_id: None,
                last_cycle: None,
                last_stage: None,
                last_verdict: None,
                summary_md: None,
                worktree_path: None,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };

            if materialize {
                let path = materialize_ticket_file(&repo_root, &record)?;
                let raw = fs::read_to_string(&path)?;
                record.source_path = Some(path.to_string_lossy().to_string());
                record.content_hash = Some(sha256_hex(&raw));
            }

            let created = store.create_ticket(&record)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&created)?);
            } else {
                println!(
                    "Created ticket {} [{}]",
                    created.id,
                    created.status.as_str()
                );
                if let Some(src) = &created.source_path {
                    println!("Materialized: {src}");
                }
            }
            Ok(())
        }
        TicketCommands::Update {
            id,
            title,
            status,
            blocked_by,
            workflow,
            summary,
            run_id,
            write_frontmatter,
            json,
        } => {
            let parsed_status = match status.as_deref() {
                Some(s) => Some(TicketStatus::from_str(s)?),
                None => None,
            };
            let patch = TicketPatch {
                title,
                status: parsed_status,
                blocked_by,
                workflow: workflow.map(Some),
                summary_md: summary.map(Some),
                active_loop_run_id: run_id.clone().map(Some),
                ..Default::default()
            };
            let updated = store.update_ticket(&id, &patch, now_ms)?;
            let should_write_fm = write_frontmatter
                || parsed_status.is_some_and(|s| s.is_macro_transition())
                || run_id.is_some();
            if should_write_fm {
                if let Some(src) = &updated.source_path {
                    let src_path = Path::new(src);
                    if src_path.exists() {
                        update_ticket_frontmatter_file(src_path, parsed_status, run_id.as_deref())?;
                    }
                }
            }
            if parsed_status == Some(TicketStatus::Merged) {
                clean_run_state_on_merge(&store, paths, &updated, now_ms);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&updated)?);
            } else {
                println!(
                    "Updated ticket {} [{}]",
                    updated.id,
                    updated.status.as_str()
                );
            }
            Ok(())
        }
        TicketCommands::Sync { repo, json } => {
            let repo_root = resolve_repo_root(repo.as_ref())?;
            let migrated = store.migrate_legacy_daily_tasks(&legacy_path, now_ms)?;
            let mut report = sync_repo_tickets(&store, &repo_root, now_ms)?;
            report.migrated_legacy = migrated;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Synced tickets in {}: created={}, updated={}, unchanged={}, migrated_legacy={}",
                    repo_root.display(),
                    report.created,
                    report.updated,
                    report.unchanged,
                    report.migrated_legacy
                );
                for w in &report.warnings {
                    eprintln!("warning: {w}");
                }
            }
            Ok(())
        }
        TicketCommands::Lint { feature, json } => {
            let repo_root = resolve_repo_root(None)?;
            let repo_root_str = repo_root.to_string_lossy().to_string();
            let all_tickets = store.list_tickets(Some(&repo_root_str), None, None)?;
            let targets: Vec<TicketRecord> = match feature.as_deref() {
                Some(feature) => all_tickets
                    .iter()
                    .filter(|ticket| ticket.feature == feature)
                    .cloned()
                    .collect(),
                None => all_tickets.clone(),
            };
            let global_workflows_dir = paths.config_dir.join("loops/workflows");
            let report = lint_tickets(
                &targets,
                &all_tickets,
                &LintOptions {
                    repo_root: &repo_root,
                    global_workflows_dir: Some(&global_workflows_dir),
                    suggestions: Some((&store, &repo_root_str)),
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", render_lint_text(&report));
            }
            if report.has_errors() {
                bail!(
                    "ticket lint encontrou {} erro(s) estrutural(is)",
                    report.errors.len()
                );
            }
            Ok(())
        }
        TicketCommands::Delete { id } => {
            if store.delete_ticket(&id)? {
                println!("Deleted ticket {id}");
                Ok(())
            } else {
                bail!("ticket '{}' not found", id);
            }
        }
        TicketCommands::MigrateLegacy { json } => {
            let count = store.migrate_legacy_daily_tasks(&legacy_path, now_ms)?;
            if json {
                println!("{}", serde_json::json!({ "migrated": count }));
            } else {
                println!("Migrated {count} legacy daily task(s) into orch.db.");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use tempfile::TempDir;

    #[derive(Parser)]
    struct TestTicketCli {
        #[command(subcommand)]
        cmd: TicketCommands,
    }

    fn subcommand_help(name: &str) -> String {
        let mut cmd = TestTicketCli::command();
        cmd.find_subcommand_mut(name)
            .expect("subcommand exists")
            .render_help()
            .to_string()
    }

    #[test]
    fn workflow_flag_help_describes_the_loop_to_run() {
        for sub in ["create", "update"] {
            let help = subcommand_help(sub);
            assert!(
                help.contains("Loop (definition in .loops/loops/) to run"),
                "{sub} help:\n{help}"
            );
        }
    }

    #[test]
    fn lint_accepts_feature_and_json() {
        let cli = TestTicketCli::try_parse_from(["tchelvis", "lint", "--feature", "ui", "--json"])
            .expect("lint parses");
        match cli.cmd {
            TicketCommands::Lint { feature, json } => {
                assert_eq!(feature.as_deref(), Some("ui"));
                assert!(json);
            }
            _ => panic!("expected lint subcommand"),
        }
        let help = subcommand_help("lint");
        assert!(help.contains("--feature"), "{help}");
        assert!(help.contains("--json"), "{help}");
    }

    fn ticket_for_run(repo: &Path, run_id: &str) -> TicketRecord {
        TicketRecord {
            id: format!("feature/{run_id}"),
            repo_root: repo.display().to_string(),
            feature: "feature".to_string(),
            title: "Ticket".to_string(),
            status: TicketStatus::Merged,
            blocked_by: Vec::new(),
            files: Vec::new(),
            workflow: None,
            gate_cmds: Vec::new(),
            domain: Vec::new(),
            priority: "normal".to_string(),
            source_path: None,
            content_hash: None,
            briefing_md: String::new(),
            active_loop_run_id: Some(run_id.to_string()),
            last_cycle: None,
            last_stage: None,
            last_verdict: None,
            summary_md: None,
            worktree_path: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn register_run(store: &OrchStore, repo: &Path, run_id: &str, status: &str) {
        let run_dir = repo.join(".loops/runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        store
            .register_loop(&crate::orch::store::LoopRunRecord {
                run_id: run_id.to_string(),
                dir: run_dir.display().to_string(),
                workflow: "worker-reviewer".to_string(),
                status: status.to_string(),
                caller_terminal: None,
                caller_created_ms: None,
                engine_pid: None,
                engine_start_ticks: None,
                orch_run_id: None,
                notify_state: "none".to_string(),
                created_at_ms: 1,
                updated_at_ms: 1,
            })
            .unwrap();
    }

    #[test]
    fn clean_on_merge_removes_pass_workspace_and_keeps_history() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_dir.join("loops.toml"),
            "[retention]\nclean_on_merge = true\n",
        )
        .unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();

        register_run(&store, &repo, "run-pass", "PASS");
        let pass_state = paths.state_dir.join("loops/run-pass");
        fs::create_dir_all(pass_state.join("workspace/src")).unwrap();
        fs::create_dir_all(pass_state.join("home-overlay")).unwrap();
        fs::write(pass_state.join("workspace/src/main.rs"), "fn main() {}").unwrap();

        register_run(&store, &repo, "run-error", "ERROR");
        let error_state = paths.state_dir.join("loops/run-error");
        fs::create_dir_all(error_state.join("workspace")).unwrap();

        clean_run_state_on_merge(&store, &paths, &ticket_for_run(&repo, "run-pass"), 2);
        assert!(!pass_state.exists(), "PASS workspace must be cleaned");
        assert!(
            store.get_loop("run-pass").unwrap().is_some(),
            "loop history must remain in orch.db"
        );

        clean_run_state_on_merge(&store, &paths, &ticket_for_run(&repo, "run-error"), 3);
        assert!(
            error_state.exists(),
            "a non-PASS run must not be cleaned on merge"
        );
    }

    #[test]
    fn clean_on_merge_honors_project_override_and_default_off() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".loops")).unwrap();
        let paths = CockpitPaths {
            home_dir: tmp.path().to_path_buf(),
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            state_dir: tmp.path().join("state"),
            runtime_dir: tmp.path().join("runtime"),
        };
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_dir.join("loops.toml"),
            "[retention]\nclean_on_merge = false\n",
        )
        .unwrap();
        fs::write(
            repo.join(".loops/config.toml"),
            "[retention]\nclean_on_merge = true\n",
        )
        .unwrap();
        let store = OrchStore::open(&paths.orch_db_file()).unwrap();
        register_run(&store, &repo, "run-pass", "PASS");
        let state = paths.state_dir.join("loops/run-pass");
        fs::create_dir_all(state.join("workspace")).unwrap();

        clean_run_state_on_merge(&store, &paths, &ticket_for_run(&repo, "run-pass"), 2);
        assert!(!state.exists(), "project override must enable the cleanup");

        // The default is off: without any override the linked run is left untouched.
        register_run(&store, &repo, "run-default", "PASS");
        let default_state = paths.state_dir.join("loops/run-default");
        fs::create_dir_all(default_state.join("workspace")).unwrap();
        fs::remove_file(repo.join(".loops/config.toml")).unwrap();
        fs::write(
            paths.config_dir.join("loops.toml"),
            "[retention]\nclean_on_merge = false\n",
        )
        .unwrap();
        clean_run_state_on_merge(&store, &paths, &ticket_for_run(&repo, "run-default"), 2);
        assert!(default_state.exists());
    }

    #[test]
    fn ticket_cli_accepts_loop_and_workflow_flags() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: TicketCommands,
        }

        let created_loop = Wrapper::try_parse_from([
            "ticket",
            "create",
            "--title",
            "T1",
            "--loop",
            "worker-reviewer",
        ])
        .unwrap();
        assert!(matches!(
            created_loop.cmd,
            TicketCommands::Create {
                workflow: Some(ref wf),
                ..
            } if wf == "worker-reviewer"
        ));

        let created_wf =
            Wrapper::try_parse_from(["ticket", "create", "--title", "T2", "--workflow", "worker"])
                .unwrap();
        assert!(matches!(
            created_wf.cmd,
            TicketCommands::Create {
                workflow: Some(ref wf),
                ..
            } if wf == "worker"
        ));

        let updated_loop = Wrapper::try_parse_from([
            "ticket",
            "update",
            "t-1",
            "--loop",
            "planner-worker-reviewer",
        ])
        .unwrap();
        assert!(matches!(
            updated_loop.cmd,
            TicketCommands::Update {
                workflow: Some(ref wf),
                ..
            } if wf == "planner-worker-reviewer"
        ));

        let updated_wf =
            Wrapper::try_parse_from(["ticket", "update", "t-1", "--workflow", "worker-reviewer"])
                .unwrap();
        assert!(matches!(
            updated_wf.cmd,
            TicketCommands::Update {
                workflow: Some(ref wf),
                ..
            } if wf == "worker-reviewer"
        ));
    }
}
