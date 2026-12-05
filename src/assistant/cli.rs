use crate::assistant::client::{resolve_assistant_key, HttpLlmClient, LlmClient};
use crate::assistant::context::{
    apply_assistant_actions, build_board_context, build_chat_messages,
    build_plan_tickets_messages, build_summarize_ticket_messages, parse_assistant_actions,
};
use crate::assistant::key_store;
use crate::config::{CockpitConfig, CockpitPaths};
use crate::orch::store::OrchStore;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Subcommand)]
pub enum AssistantCommands {
    /// Ask the configured LLM about the current board/project state
    Ask {
        /// Prompt or question
        prompt: String,
        /// Optional ticket ID to include detailed briefing/report context for
        #[arg(long)]
        ticket: Option<String>,
        /// Automatically apply any proposed `tchelvis-actions` to orch.db and .loops/tickets
        #[arg(long)]
        apply: bool,
    },
    /// Generate a concise delivery summary for a ticket
    Summarize {
        /// Ticket ID (e.g. ui/01)
        ticket_id: String,
        /// Automatically apply the generated summary_md to orch.db
        #[arg(long)]
        apply: bool,
    },
    /// Break a goal into tickets and DAG dependencies
    Plan {
        /// Feature or goal description
        goal: String,
        /// Automatically create and materialize proposed tickets
        #[arg(long)]
        apply: bool,
    },
    /// Save the assistant API key to ~/.config/tchelvis/assistant_api_key (0600)
    SetKey {
        /// API key (reads from stdin if omitted)
        key: Option<String>,
    },
    /// Show configured assistant provider, endpoint, model, and key status
    Status,
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn resolve_repo_root() -> PathBuf {
    if let Ok(out) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(&s);
                return fs::canonicalize(&p).unwrap_or(p);
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    fs::canonicalize(&cwd).unwrap_or(cwd)
}

pub fn execute_assistant_command(
    cmd: AssistantCommands,
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
) -> Result<()> {
    match cmd {
        AssistantCommands::Status => {
            let key = resolve_assistant_key(&cfg.assistant, paths);
            println!("Provider:    {}", cfg.assistant.provider.as_str());
            println!("Base URL:    {}", cfg.assistant.base_url);
            println!("Model:       {}", cfg.assistant.model);
            if let Some(ref c) = cfg.assistant.cli_command {
                println!("CLI command: {c}");
            }
            println!(
                "API key:     {}",
                if key.is_some() {
                    "configured (redacted)"
                } else {
                    "not set"
                }
            );
            Ok(())
        }
        AssistantCommands::SetKey { key } => {
            let value = match key {
                Some(k) => k,
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .context("failed reading API key from stdin")?;
                    buf
                }
            };
            let path = key_store::assistant_key_path(paths);
            key_store::write_key_file(&path, &value)?;
            println!("Saved assistant API key to {}", path.display());
            Ok(())
        }
        AssistantCommands::Ask {
            prompt,
            ticket,
            apply,
        } => {
            let repo = resolve_repo_root();
            let store = OrchStore::open(&paths.orch_db_file())?;
            let ctx = build_board_context(&store, &repo, ticket.as_deref())?;
            let msgs = build_chat_messages(&ctx, &[], &prompt);
            run_and_print(&store, &repo, cfg, paths, &msgs, apply)
        }
        AssistantCommands::Summarize { ticket_id, apply } => {
            let repo = resolve_repo_root();
            let store = OrchStore::open(&paths.orch_db_file())?;
            if store.get_ticket(&ticket_id)?.is_none() {
                bail!("ticket '{}' not found in orch.db", ticket_id);
            }
            let ctx = build_board_context(&store, &repo, Some(&ticket_id))?;
            let msgs = build_summarize_ticket_messages(&ctx, &ticket_id);
            run_and_print(&store, &repo, cfg, paths, &msgs, apply)
        }
        AssistantCommands::Plan { goal, apply } => {
            let repo = resolve_repo_root();
            let store = OrchStore::open(&paths.orch_db_file())?;
            let ctx = build_board_context(&store, &repo, None)?;
            let msgs = build_plan_tickets_messages(&ctx, &goal);
            run_and_print(&store, &repo, cfg, paths, &msgs, apply)
        }
    }
}

fn run_and_print(
    store: &OrchStore,
    repo: &Path,
    cfg: &CockpitConfig,
    paths: &CockpitPaths,
    msgs: &[crate::assistant::client::ChatMessage],
    apply: bool,
) -> Result<()> {
    let api_key = resolve_assistant_key(&cfg.assistant, paths);
    let client = HttpLlmClient::new(cfg.assistant.clone(), api_key);
    let raw = client.complete(msgs)?;
    let (cleaned, actions) = parse_assistant_actions(&raw);
    if !cleaned.is_empty() {
        println!("{cleaned}");
    }
    if !actions.is_empty() {
        if apply {
            let applied = apply_assistant_actions(store, repo, &actions, true, unix_now_ms())?;
            println!("\nApplied {} action(s):", applied.len());
            for line in applied {
                println!("  - {line}");
            }
        } else {
            println!(
                "\nProposed {} action(s) (re-run with --apply to persist):",
                actions.len()
            );
            println!("{}", serde_json::to_string_pretty(&actions)?);
        }
    }
    Ok(())
}
