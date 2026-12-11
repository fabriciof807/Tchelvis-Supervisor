use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;
use tchelvis::config::{CockpitConfig, CockpitPaths};
use tchelvis::daemon::{run_daemon_with_idle_timeout, DEFAULT_IDLE_SHUTDOWN_SECS};
use tchelvis::doctor::run_doctor;
use tchelvis::logging::{init_logging, read_filtered_logs};
use tchelvis::orch::store::OrchStore;
use tchelvis::runtime::exec_shim::run_exec_shim;
use tchelvis::runtime::model::{ProgramState, ProgramStatus};
use tchelvis::runtime::osc7501::Osc7501Event;
use tchelvis::runtime::select::select_runtime;
use tchelvis::runtime::store::PaneStore;
use tchelvis::setup::{run_setup_with, run_uninstall, SetupOptions};

#[derive(Debug, Parser)]
#[command(
    name = "tchelvis",
    version = tchelvis::version::long_version(),
    about = "TUI-first multi-agent DAG orchestrator, sandboxed loop runner, and ticket board"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the single-instance on-demand orch/loop relay daemon
    Daemon {
        /// Custom Unix domain socket path
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Idle shutdown timeout in seconds (0 = never auto-exit)
        #[arg(long)]
        idle_secs: Option<u64>,
    },
    /// Attach, remove (`k=`), or view `cockpit.*` provenance labels on a Herdr terminal
    Label {
        /// Terminal address or name
        terminal: String,
        /// Key=value pairs (e.g., cockpit.agent=claude or agent=claude; `k=` removes key)
        pairs: Vec<String>,
    },
    /// Verify hc runtime, hook hashes, orch.db, and installed agent skills
    Doctor {
        /// Output DoctorReport JSON
        #[arg(long)]
        json: bool,
        /// Write a secret-redacted diagnostic bundle to the specified path
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Configure shell helpers, coding agent hooks, skills, systemd unit, and default loops
    Setup {
        /// Preview planned file changes without modifying disk
        #[arg(long)]
        dry_run: bool,
        /// Comma-separated targets: shell,claude,opencode,pi,skills,systemd,default-loops
        #[arg(long)]
        only: Option<String>,
        /// Comma-separated targets to skip
        #[arg(long)]
        skip: Option<String>,
        /// Verify installed asset SHA-256 hashes without modifying files
        #[arg(long)]
        verify: bool,
        /// Roll back all Tchelvis-managed changes using setup-manifest.json
        #[arg(long)]
        undo: bool,
        /// Write ~/.config/systemd/user/tchelvis.service
        #[arg(long)]
        systemd: bool,
        /// Generate or regenerate global default loops in ~/.config/tchelvis/loops/
        #[arg(long)]
        default_loops: bool,
        /// When used with --undo, also purge Tchelvis directories and remove the tchelvis binary
        #[arg(long)]
        purge: bool,
    },
    /// Remove all Tchelvis-managed hooks, fenced shell blocks, skills, and manifest state
    Uninstall {
        /// Preview planned rollback actions without modifying disk
        #[arg(long)]
        dry_run: bool,
        /// Proceed even if warnings occur
        #[arg(long)]
        force: bool,
        /// Also delete ~/.config/tchelvis, ~/.local/share/tchelvis, ~/.local/state/tchelvis, runtime sockets, and the tchelvis binary
        #[arg(long)]
        purge: bool,
    },
    /// Update tchelvis from GitHub Releases
    Update {
        /// Release channel (stable or nightly)
        #[arg(long)]
        channel: Option<String>,
        /// Check for updates without installing (exits 0 if available, 1 if up to date)
        #[arg(long)]
        check: bool,
        /// Output JSON (with --check)
        #[arg(long)]
        json: bool,
        /// Skip running `tchelvis setup` after replacing the binary
        #[arg(long)]
        no_setup: bool,
        /// Reinstall even if already on the latest version/commit
        #[arg(long)]
        force: bool,
    },
    /// View redacted structured JSONL logs
    Logs {
        /// Filter by terminal/agent ID
        #[arg(long)]
        agent: Option<String>,
        /// Filter by provider name
        #[arg(long)]
        provider: Option<String>,
        /// Maximum number of log lines to display
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Launch the interactive Ratatui TUI dashboard
    Tui,
    /// Launch the interactive React web UI and local HTTP server
    Web {
        /// Bind address for the HTTP server
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port for the HTTP server
        #[arg(long, default_value_t = 3000)]
        port: u16,
        /// Do not automatically open the web UI in the default browser
        #[arg(long)]
        no_open: bool,
    },
    /// Multi-agent parent-child orchestration and mailbox commands
    Orch {
        #[command(subcommand)]
        action: tchelvis::orch::cli::OrchCommands,
    },
    /// Execute and manage declarative multi-agent loops in sandbox
    Loop {
        #[command(subcommand)]
        action: tchelvis::loops::cli::LoopCommands,
    },
    /// Run and control chained-loop workflows (one at a time per repository)
    Workflow {
        #[command(subcommand)]
        action: tchelvis::loops::workflow_cli::WorkflowCommands,
    },
    /// Run, inspect, pause, resume, or stop ticket DAG campaigns
    Campaign {
        #[command(subcommand)]
        action: tchelvis::loops::campaign_cli::CampaignCommands,
    },
    /// Manage unified tickets, markdown sync, and DAG dependencies in orch.db
    Ticket {
        #[command(subcommand)]
        action: tchelvis::tickets::cli::TicketCommands,
    },
    /// On-demand LLM assistant for planning tickets, summarizing runs, and querying board state
    Assistant {
        #[command(subcommand)]
        action: tchelvis::assistant::cli::AssistantCommands,
    },
    /// Execute a command inside an OSC 7501 status-capturing PTY shim
    Exec {
        /// Spawn token associating this process with a multiplexer pane
        #[arg(long)]
        token: Option<String>,
        /// Multiplexer backend name
        #[arg(long)]
        backend: Option<String>,
        /// Command and arguments to execute
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        argv: Vec<String>,
    },
}

const VALID_LABEL_KEYS: [&str; 6] = [
    "cockpit.agent",
    "cockpit.parent",
    "cockpit.orch.role",
    "cockpit.orch.run",
    "cockpit.orch.task",
    "cockpit.orch.dispatch",
];

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = CockpitPaths::resolve()?;
    let _ = paths.ensure_dirs();
    let _ = init_logging(&paths.log_file());
    let cfg = CockpitConfig::load_or_default(&paths)?;

    match cli.command {
        Commands::Daemon { socket, idle_secs } => {
            // SAFETY: ignore SIGHUP so even directly invoked daemons survive controlling-TTY hangup.
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            let idle = Duration::from_secs(idle_secs.unwrap_or(DEFAULT_IDLE_SHUTDOWN_SECS));
            run_daemon_with_idle_timeout(cfg, paths, socket, idle).await
        }
        Commands::Label { terminal, pairs } => {
            let selected = select_runtime(&cfg, &paths).await?;
            let mux = selected.mux.as_ref();
            if pairs.is_empty() {
                let term = mux.get(&terminal).await?;
                for (k, v) in term
                    .labels
                    .iter()
                    .filter(|(k, _)| k.starts_with("cockpit."))
                {
                    println!("{k}={v}");
                }
                return Ok(());
            }
            let mut label_pairs = Vec::with_capacity(pairs.len());
            for pair in pairs {
                let Some((raw_k, v)) = pair.split_once('=') else {
                    bail!(
                        "Invalid label syntax '{}'; expected key=value or key=",
                        pair
                    );
                };
                let full_k = if raw_k.starts_with("cockpit.") {
                    raw_k.to_string()
                } else {
                    format!("cockpit.{raw_k}")
                };
                if !VALID_LABEL_KEYS.contains(&full_k.as_str()) {
                    bail!(
                        "Unsupported Tchelvis label key '{}'. Valid keys: {}",
                        full_k,
                        VALID_LABEL_KEYS.join(", ")
                    );
                }
                label_pairs.push((full_k, v.to_string()));
            }
            mux.set_labels(&terminal, &label_pairs).await?;
            Ok(())
        }
        Commands::Doctor { json, bundle } => {
            let rep = run_doctor(&cfg, &paths, bundle.as_deref()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                print_human_doctor(&rep);
            }
            Ok(())
        }
        Commands::Setup {
            dry_run,
            only,
            skip,
            verify,
            undo,
            systemd,
            default_loops,
            purge,
        } => {
            let opts = SetupOptions {
                dry_run,
                only,
                skip,
                verify_only: verify,
                undo,
                systemd,
                default_loops,
                purge,
            };
            let rep = run_setup_with(&paths, &opts, &mut |path| {
                use std::io::IsTerminal;
                if !std::io::stdin().is_terminal() {
                    return false;
                }
                let mut err = std::io::stderr();
                let mut stdin = std::io::stdin().lock();
                confirm_replace_skill_io(path, &mut stdin, &mut err)
            })?;
            println!("Tchelvis {} (dry_run={}):", rep.action, rep.dry_run);
            for line in &rep.planned_or_applied {
                println!("  - {line}");
            }
            if !rep.verified_ok {
                bail!("Setup verification reported mismatches");
            }
            Ok(())
        }
        Commands::Uninstall {
            dry_run,
            force: _,
            purge,
        } => {
            let rep = run_uninstall(&paths, dry_run, purge, None)?;
            println!("Tchelvis {} (dry_run={}):", rep.action, rep.dry_run);
            for line in &rep.planned_or_applied {
                println!("  - {line}");
            }
            Ok(())
        }
        Commands::Update {
            channel,
            check,
            json,
            no_setup,
            force,
        } => {
            if json && !check {
                println!(
                    "{}",
                    serde_json::json!({ "error": "--json is only supported with --check" })
                );
                std::process::exit(1);
            }
            let parsed_channel = match channel {
                Some(ref raw) => match tchelvis::update::Channel::parse(raw) {
                    Some(ch) => Some(ch),
                    None => {
                        let msg = format!("unknown channel '{raw}' (expected stable or nightly)");
                        if json {
                            println!("{}", serde_json::json!({ "error": msg }));
                            std::process::exit(1);
                        }
                        bail!("{msg}");
                    }
                },
                None => None,
            };
            tchelvis::update::run_update(parsed_channel, check, json, no_setup, force)
        }
        Commands::Logs {
            agent,
            provider,
            lines,
        } => {
            let entries = read_filtered_logs(
                &paths.log_file(),
                agent.as_deref(),
                provider.as_deref(),
                lines,
            )?;
            for line in entries {
                println!("{line}");
            }
            Ok(())
        }
        Commands::Tui => {
            tokio::task::spawn_blocking(tchelvis::tui::run_tui)
                .await
                .context("TUI task panicked")??;
            Ok(())
        }
        Commands::Web {
            host,
            port,
            no_open,
        } => tchelvis::web::run_web_server(cfg, paths, host, port, no_open).await,
        Commands::Orch { action } => {
            tchelvis::orch::cli::execute_orch_command(action, &cfg, &paths).await
        }
        Commands::Loop { action } => {
            let code = tchelvis::loops::cli::execute_loop_command(action, &paths).await;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Workflow { action } => {
            let code = tokio::task::spawn_blocking(move || {
                tchelvis::loops::workflow_cli::execute_workflow_command(action)
            })
            .await
            .context("workflow task panicked")?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Campaign { action } => {
            let paths = paths.clone();
            let code = tokio::task::spawn_blocking(move || {
                tchelvis::loops::campaign_cli::execute_campaign_command(action, &paths)
            })
            .await
            .context("campaign task panicked")?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Ticket { action } => {
            tchelvis::tickets::cli::execute_ticket_command(action, &paths)
        }
        Commands::Assistant { action } => {
            tchelvis::assistant::cli::execute_assistant_command(action, &cfg, &paths)
        }
        Commands::Exec {
            token,
            backend,
            argv,
        } => {
            let resolved_token = token.or_else(|| {
                std::env::var("TCHELVIS_SPAWN_TOKEN")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
            let resolved_backend = backend.or_else(|| {
                std::env::var("TCHELVIS_BACKEND")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
            let resolved_pane_id = tchelvis::runtime::select::resolve_caller_pane_env();

            let orch = OrchStore::open(&paths.orch_db_file())?;
            let store = PaneStore::new(orch);
            store.ensure_schema()?;

            let code = run_exec_shim(&argv, move |event| {
                let now_ms = chrono::Utc::now().timestamp_millis();
                let status = match event {
                    Osc7501Event::Status(st) => st,
                    Osc7501Event::Clear => ProgramStatus {
                        state: ProgramState::Idle,
                        since_ms: now_ms,
                        ..Default::default()
                    },
                };
                if let Some(tok) = &resolved_token {
                    let _ = store.upsert_status_by_token(tok, &status, now_ms);
                } else if let (Some(b), Some(pid)) = (&resolved_backend, &resolved_pane_id) {
                    let _ = store.upsert_status(b, pid, &status, now_ms);
                }
            })?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn print_human_doctor(rep: &tchelvis::doctor::DoctorReport) {
    println!(
        "Tchelvis Doctor v{} — overall: {}",
        rep.tchelvis_version, rep.overall_status
    );
    println!("\nSystem Checks:");
    for c in &rep.checks {
        println!("  [{:<13}] {:<14} {}", c.status, c.name, c.detail);
    }
}

fn confirm_replace_skill_io(
    path: &std::path::Path,
    reader: &mut dyn std::io::BufRead,
    writer: &mut dyn std::io::Write,
) -> bool {
    let _ = write!(
        writer,
        "'{}' already exists and is not managed by tchelvis. Overwrite? [y/N]: ",
        path.display()
    );
    let _ = writer.flush();
    let mut input = String::new();
    match reader.read_line(&mut input) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(
            input.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "s" | "sim"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn confirm_replace_skill_io_matches_contract() {
        let p = std::path::Path::new("/tmp/to-tickets/SKILL.md");
        for yes in ["y\n", "Y\n", "yes\n", "s\n", "sim\n", "  SIM  \n"] {
            let mut out = Vec::new();
            let mut cursor = std::io::Cursor::new(yes.as_bytes());
            assert!(
                confirm_replace_skill_io(p, &mut cursor, &mut out),
                "expected true for {yes:?}"
            );
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "'/tmp/to-tickets/SKILL.md' already exists and is not managed by tchelvis. Overwrite? [y/N]: "
            );
        }
        for no in ["\n", "n\n", "no\n", "nao\n", ""] {
            let mut out = Vec::new();
            let mut cursor = std::io::Cursor::new(no.as_bytes());
            assert!(
                !confirm_replace_skill_io(p, &mut cursor, &mut out),
                "expected false for {no:?}"
            );
        }
    }

    #[test]
    fn workflow_help_lists_subcommands() {
        let err = Cli::try_parse_from(["tchelvis", "workflow", "--help"]).unwrap_err();
        let help = err.to_string();
        for sub in ["list", "run", "status", "resume", "skip", "abort", "stop"] {
            assert!(help.contains(sub), "missing {sub}: {help}");
        }
    }

    #[test]
    fn campaign_help_lists_subcommands() {
        let err = Cli::try_parse_from(["tchelvis", "campaign", "--help"]).unwrap_err();
        let help = err.to_string();
        for sub in ["run", "status", "pause", "resume", "stop"] {
            assert!(help.contains(sub), "missing {sub}: {help}");
        }
    }

    #[test]
    fn setup_accepts_default_loops_flag() {
        let cli = Cli::try_parse_from(["tchelvis", "setup", "--default-loops"]).unwrap();
        match cli.command {
            Commands::Setup { default_loops, .. } => assert!(default_loops),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
