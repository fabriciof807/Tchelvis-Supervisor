use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tchelvis::config::{CockpitConfig, CockpitPaths};
use tchelvis::daemon::{collect_once, query_socket_once, run_daemon};
use tchelvis::doctor::run_doctor;
use tchelvis::herdr::HerdrClient;
use tchelvis::logging::{init_logging, read_filtered_logs};
use tchelvis::model::{
    AgentRow, AttentionState, CockpitSnapshot, InspectResponse, IpcOp, IpcRequest,
};
use tchelvis::setup::{run_setup_with, run_uninstall, SetupOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;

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
    /// Run the single-instance background service or a single collection cycle
    Daemon {
        /// Execute one snapshot cycle and exit
        #[arg(long)]
        once: bool,
        /// Custom Unix domain socket path
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Show live and recent coding agent fleet status
    Status {
        /// Output full CockpitSnapshot JSON
        #[arg(long)]
        json: bool,
        /// Force immediate external provider refresh
        #[arg(long)]
        refresh: bool,
        /// Include plain non-agent shells
        #[arg(long)]
        all: bool,
        /// Do not auto-spawn background daemon if socket is absent
        #[arg(long)]
        no_spawn: bool,
    },
    /// Stream live fleet updates from the Cockpit daemon
    Watch {
        /// Output newline-delimited CockpitSnapshot JSON lines
        #[arg(long)]
        json: bool,
    },
    /// Inspect correlation provenance, PR/CI/review/deploy details, tickets, Slack, and runbooks for one terminal
    Inspect {
        /// Terminal address (e.g., t7) or name
        terminal: String,
        /// Output InspectResponse JSON
        #[arg(long)]
        json: bool,
    },
    /// Attach, remove (`k=`), or view `cockpit.*` provenance labels on a Herdr terminal
    Label {
        /// Terminal address or name
        terminal: String,
        /// Key=value pairs (e.g., cockpit.issue=ENG-42 or issue=ENG-42; `k=` removes key)
        pairs: Vec<String>,
    },
    /// Verify hc runtime, hook hashes, Herdr mod schema, SQLite store, and provider health
    Doctor {
        /// Output DoctorReport JSON
        #[arg(long)]
        json: bool,
        /// Write a secret-redacted diagnostic bundle to the specified path
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Configure shell helpers, coding agent hooks, and Herdr Desktop mod assets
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
        /// Roll back all Cockpit-managed changes using setup-manifest.json
        #[arg(long)]
        undo: bool,
        /// Write ~/.config/systemd/user/tchelvis.service
        #[arg(long)]
        systemd: bool,
        /// Generate or regenerate global default loops in ~/.config/tchelvis/loops/
        #[arg(long)]
        default_loops: bool,
        /// When used with --undo, also purge Cockpit directories and remove the tchelvis binary
        #[arg(long)]
        purge: bool,
    },
    /// Remove all Cockpit-managed hooks, fenced shell blocks, mod files, and manifest state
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
        Commands::Daemon { once, socket } => {
            if once {
                let herdr = HerdrClient::default();
                let snap = collect_once(&cfg, &paths, &herdr, false, false).await?;
                println!("{}", serde_json::to_string_pretty(&snap)?);
                return Ok(());
            }
            run_daemon(cfg, paths, socket).await
        }
        Commands::Status {
            json,
            refresh,
            all,
            no_spawn,
        } => {
            let snap = obtain_snapshot(&cfg, &paths, refresh, all, no_spawn).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                print_human_status(&snap);
            }
            Ok(())
        }
        Commands::Watch { json } => {
            let sock = paths.socket_file();
            if !sock.exists() {
                let _ = tchelvis::daemon::ensure_daemon_running(&paths).await;
            }
            if let Ok(stream) = UnixStream::connect(&sock).await {
                let (read_half, mut write_half) = stream.into_split();
                let req = IpcRequest {
                    op: IpcOp::Watch,
                    terminal: None,
                    include_all: false,
                };
                let mut line = serde_json::to_string(&req)?;
                line.push('\n');
                write_half.write_all(line.as_bytes()).await?;

                let mut reader = BufReader::new(read_half);
                let mut incoming = String::new();
                loop {
                    incoming.clear();
                    let n = reader.read_line(&mut incoming).await?;
                    if n == 0 {
                        break;
                    }
                    if json {
                        print!("{incoming}");
                    } else if let Ok(snap) =
                        serde_json::from_str::<CockpitSnapshot>(incoming.trim())
                    {
                        print!("\x1b[2J\x1b[H");
                        print_human_status(&snap);
                    }
                }
                Ok(())
            } else {
                let snap = obtain_snapshot(&cfg, &paths, false, false, true).await?;
                if json {
                    println!("{}", serde_json::to_string(&snap)?);
                } else {
                    print_human_status(&snap);
                }
                Ok(())
            }
        }
        Commands::Inspect { terminal, json } => {
            let sock = paths.socket_file();
            let req = IpcRequest {
                op: IpcOp::Inspect,
                terminal: Some(terminal.clone()),
                include_all: true,
            };
            let resp: InspectResponse = match query_socket_once(&sock, &req).await {
                Ok(r) => r,
                Err(_) => {
                    let herdr = HerdrClient::default();
                    let snap = collect_once(&cfg, &paths, &herdr, true, false).await?;
                    let agent = snap
                        .agents
                        .into_iter()
                        .find(|a| a.address == terminal || a.name == terminal)
                        .with_context(|| format!("terminal '{}' not found", terminal))?;
                    InspectResponse { agent }
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print_human_inspect(&resp);
            }
            Ok(())
        }
        Commands::Label { terminal, pairs } => {
            let herdr = HerdrClient::default();
            if pairs.is_empty() {
                let mut rpc = None;
                let term = herdr.get_terminal(&mut rpc, &terminal).await?;
                for (k, v) in term
                    .labels
                    .iter()
                    .filter(|(k, _)| k.starts_with("cockpit."))
                {
                    println!("{k}={v}");
                }
                return Ok(());
            }
            let mut normalized_args = vec!["label".to_string(), terminal];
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
                        "Unsupported Cockpit label key '{}'. Valid keys: {}",
                        full_k,
                        VALID_LABEL_KEYS.join(", ")
                    );
                }
                normalized_args.push(format!("{full_k}={v}"));
            }
            let status = Command::new(herdr.hc_bin())
                .args(&normalized_args)
                .status()
                .await
                .context("failed invoking `hc label`")?;
            if !status.success() {
                bail!("`hc label` exited with {}", status);
            }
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
            println!("Cockpit {} (dry_run={}):", rep.action, rep.dry_run);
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
            println!("Cockpit {} (dry_run={}):", rep.action, rep.dry_run);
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
    }
}

async fn obtain_snapshot(
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
    refresh: bool,
    include_all: bool,
    no_spawn: bool,
) -> Result<CockpitSnapshot> {
    let sock = paths.socket_file();
    let req = IpcRequest {
        op: if refresh {
            IpcOp::Refresh
        } else {
            IpcOp::Status
        },
        terminal: None,
        include_all,
    };

    if let Ok(snap) = query_socket_once::<CockpitSnapshot>(&sock, &req).await {
        return Ok(snap);
    }

    if !no_spawn {
        let _ = tchelvis::daemon::ensure_daemon_running(paths).await;
        if let Ok(snap) = query_socket_once::<CockpitSnapshot>(&sock, &req).await {
            return Ok(snap);
        }
    }

    let herdr = HerdrClient::default();
    collect_once(cfg, paths, &herdr, include_all, refresh).await
}

fn print_human_status(snap: &CockpitSnapshot) {
    println!(
        "COCKPIT v{} | herdr={} | live={} (blocked={} working={} done={} idle={}) | recent_finished={}",
        snap.cockpit_version,
        if snap.herdr_connected { "connected" } else { "offline" },
        snap.summary.total_live,
        snap.summary.blocked,
        snap.summary.working,
        snap.summary.done,
        snap.summary.idle,
        snap.summary.recent_finished
    );
    println!(
        "{:<8} {:<14} {:<10} {:<18} {:<22} {:<12} {:<14}",
        "ADDR", "NAME", "AGENT", "STATE", "BRANCH", "TICKET", "PR / CI"
    );
    println!("{}", "-".repeat(102));

    for row in &snap.agents {
        println!("{}", format_human_status_row(row));
    }
}

fn format_human_status_row(row: &AgentRow) -> String {
    let state_str = match &row.attention_state {
        AttentionState::Blocked { kind, .. } => format!("BLOCKED({})", kind.as_str()),
        other => {
            if !row.lifecycle.is_live() {
                "finished".to_string()
            } else if matches!(
                row.attention_state,
                AttentionState::Idle | AttentionState::Done { .. }
            ) && !row.active_children.is_empty()
            {
                format!("Waiting on children ({})", row.active_children.len())
            } else {
                other.label().to_string()
            }
        }
    };
    let branch = row
        .workspace
        .git_branch
        .as_deref()
        .unwrap_or("Local / No PR");
    let ticket = row
        .labels
        .get("cockpit.issue")
        .cloned()
        .unwrap_or_else(|| "-".into());
    let pr_ci = "-".to_string();
    let name_col = if row
        .labels
        .get("cockpit.loop_run")
        .is_some_and(|v| !v.trim().is_empty())
    {
        row.name.clone()
    } else {
        truncate_col(&row.name, 14)
    };
    format!(
        "{:<8} {:<14} {:<10} {:<18} {:<22} {:<12} {:<14}",
        row.address,
        name_col,
        row.agent_kind.as_str(),
        truncate_col(&state_str, 18),
        truncate_col(branch, 22),
        truncate_col(&ticket, 12),
        truncate_col(&pr_ci, 14),
    )
}

fn print_human_inspect(resp: &InspectResponse) {
    let a = &resp.agent;
    println!("Terminal: {} ({})", a.name, a.address);
    println!("Agent Kind: {}", a.agent_kind.as_str());
    println!("Lifecycle: {:?}", a.lifecycle);
    println!("Attention State: {:?}", a.attention_state);
    if !a.blocked_children.is_empty() {
        println!("Blocked Children: {}", a.blocked_children.join(", "));
    }
    if !a.active_children.is_empty() {
        println!("Active Children: {}", a.active_children.join(", "));
    }
    println!("Workspace CWD: {}", a.workspace.cwd);
    println!(
        "Git Branch: {} (HEAD: {})",
        a.workspace.git_branch.as_deref().unwrap_or("none"),
        a.workspace.git_head_sha.as_deref().unwrap_or("none")
    );
}

fn print_human_doctor(rep: &tchelvis::doctor::DoctorReport) {
    println!(
        "Cockpit Doctor v{} — overall: {}",
        rep.cockpit_version, rep.overall_status
    );
    println!("\nSystem Checks:");
    for c in &rep.checks {
        println!("  [{:<13}] {:<14} {}", c.status, c.name, c.detail);
    }
}

fn truncate_col(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn confirm_replace_skill_io(
    path: &std::path::Path,
    reader: &mut dyn std::io::BufRead,
    writer: &mut dyn std::io::Write,
) -> bool {
    let _ = write!(
        writer,
        "'{}' já existe e não é do tchelvis. Sobrescrever? [y/N]: ",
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
                "'/tmp/to-tickets/SKILL.md' já existe e não é do tchelvis. Sobrescrever? [y/N]: "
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
    fn setup_accepts_default_loops_flag() {
        let cli = Cli::try_parse_from(["tchelvis", "setup", "--default-loops"]).unwrap();
        match cli.command {
            Commands::Setup { default_loops, .. } => assert!(default_loops),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn format_human_status_row_preserves_loop_run_id() {
        let mut labels = std::collections::BTreeMap::new();
        labels.insert(
            "cockpit.loop_run".to_string(),
            "20261124-193000-cafe".to_string(),
        );
        let row = AgentRow {
            address: "t-loop".to_string(),
            name: "loop-20261124-193000-cafe".to_string(),
            agent_kind: tchelvis::model::AgentKind::PlainShell,
            lifecycle: tchelvis::model::AgentLifecycle::Live,
            attention_state: AttentionState::Working {
                message: Some("loop 20261124-193000-cafe".to_string()),
            },
            workspace: Default::default(),
            labels,
            blocked_children: vec![],
            active_children: vec![],
            loop_progress: None,
            parent: None,
            prompt_destructive: false,
            turn: 0,
            reported: false,
            updated_at: 0,
        };
        let line = format_human_status_row(&row);
        assert!(line.contains("loop-20261124-193000-cafe"), "{line}");
        assert!(line.contains("working"), "{line}");
    }
}
