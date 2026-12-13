//! End-to-end campaign DAG: real git repository, ticket waves, integration merges and a partial
//! ESCALATE. The loop runner is faked (no model/token spend) but every other layer is real:
//! `CampaignCommands` parsing, project config, `CampaignEngine`, the integration worktree,
//! `git merge --no-ff`, ticket status persistence and the aggregate summary.

use clap::Parser;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use tchelvis::loops::campaign::{LoopDispatch, LoopDispatcher, LoopOutcome};
use tchelvis::loops::campaign_cli::{run_command, BackgroundCampaign, CampaignCommands, Hooks};
use tchelvis::orch::store::OrchStore;
use tchelvis::tickets::{TicketRecord, TicketStatus};
use tempfile::TempDir;

#[derive(Parser)]
struct CampaignCli {
    #[command(subcommand)]
    action: CampaignCommands,
}

fn parse(args: &[&str]) -> CampaignCommands {
    let mut argv = vec!["tchelvis"];
    argv.extend_from_slice(args);
    CampaignCli::parse_from(argv).action
}

struct FakeDispatcher {
    branches: BTreeMap<String, String>,
    escalate: BTreeSet<String>,
    calls: Mutex<Vec<String>>,
    seen_integration: Mutex<BTreeMap<String, bool>>,
}

impl FakeDispatcher {
    fn new(branches: BTreeMap<String, String>, escalate: &[&str]) -> Self {
        Self {
            branches,
            escalate: escalate.iter().map(|id| (*id).to_string()).collect(),
            calls: Mutex::new(Vec::new()),
            seen_integration: Mutex::new(BTreeMap::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl LoopDispatcher for FakeDispatcher {
    fn dispatch(&self, request: &LoopDispatch) -> Result<LoopOutcome, anyhow::Error> {
        let id = request.ticket.id.clone();
        self.calls.lock().unwrap().push(id.clone());
        self.seen_integration.lock().unwrap().insert(
            id.clone(),
            request.integration_worktree.join("c.txt").exists(),
        );
        let branch = self
            .branches
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("loop/{id}"));
        let outcome = LoopOutcome::pass(request.run_id.clone(), branch);
        Ok(if self.escalate.contains(&id) {
            outcome.with_gate_flags(false, false, false)
        } else {
            outcome
        })
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo() -> (TempDir, PathBuf, String, String) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("base.txt"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (tmp, repo, branch, head)
}

fn branch_commit(repo: &Path, base: &str, branch: &str, file: &str, contents: &str) -> String {
    git(repo, &["checkout", "-q", "-b", branch, base]);
    let path = repo.join(file);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-q", "-m", "change"]);
    git(repo, &["checkout", "-q", base]);
    branch.to_string()
}

fn ticket(id: &str, blocked_by: &[&str], files: &[&str]) -> TicketRecord {
    TicketRecord {
        id: id.to_string(),
        repo_root: String::new(),
        feature: "camp".to_string(),
        title: id.to_string(),
        status: TicketStatus::Ready,
        blocked_by: blocked_by.iter().map(|s| (*s).to_string()).collect(),
        files: files.iter().map(|s| (*s).to_string()).collect(),
        workflow: Some("worker-reviewer".to_string()),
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
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

fn create_dag(store: &OrchStore, repo: &Path) {
    let repo_root = fs::canonicalize(repo)
        .unwrap()
        .to_string_lossy()
        .to_string();
    let create = |id: &str, blocked_by: &[&str], files: &[&str]| {
        let mut rec = ticket(id, blocked_by, files);
        rec.repo_root = repo_root.clone();
        store.create_ticket(&rec).unwrap();
    };
    create("camp/01", &[], &["a.txt"]);
    create("camp/02", &[], &["b.txt"]);
    create("camp/03", &["camp/01", "camp/02"], &["c.txt"]);
    create(
        "camp/04",
        &["camp/01", "camp/02", "camp/03"],
        &["integration.txt"],
    );
}

fn run_campaign(
    repo: &Path,
    store: &OrchStore,
    dispatcher: &dyn LoopDispatcher,
    auto_merge: bool,
) -> String {
    let stop = |_: &str| -> Result<(), anyhow::Error> { Ok(()) };
    let spawn = |_: &Path, _: &BackgroundCampaign| -> Result<(), anyhow::Error> { Ok(()) };
    let hooks = Hooks {
        stop_loop: &stop,
        spawn_background: &spawn,
    };
    let cmd = parse(&[
        "run",
        "camp",
        "--max-parallel",
        "2",
        if auto_merge {
            "--auto-merge"
        } else {
            "--interactive"
        },
    ]);
    let state_dir = repo.parent().unwrap().join("state");
    let mut out = Vec::new();
    run_command(repo, &state_dir, store, cmd, dispatcher, &hooks, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn dag_auto_merges_four_tickets_in_order_and_leaves_main_untouched() {
    let (_tmp, repo, base, base_head) = init_repo();
    let branches = BTreeMap::from([
        (
            "camp/01".to_string(),
            branch_commit(&repo, &base, "loop/01", "a.txt", "a\n"),
        ),
        (
            "camp/02".to_string(),
            branch_commit(&repo, &base, "loop/02", "b.txt", "b\n"),
        ),
        (
            "camp/03".to_string(),
            branch_commit(&repo, &base, "loop/03", "c.txt", "c\n"),
        ),
        (
            "camp/04".to_string(),
            branch_commit(&repo, &base, "loop/04", "integration.txt", "done\n"),
        ),
    ]);
    let store = OrchStore::open_in_memory().unwrap();
    create_dag(&store, &repo);
    let dispatcher = FakeDispatcher::new(branches, &[]);

    let output = run_campaign(&repo, &store, &dispatcher, true);
    assert!(output.contains("campaign: camp"), "{output}");
    assert!(output.contains("status: completed"), "{output}");
    assert!(output.contains("branch: integration/camp"), "{output}");
    assert!(
        output.contains("merged: camp/01, camp/02, camp/03, camp/04"),
        "{output}"
    );
    assert!(output.contains("summary: 4 PASS mergeados"), "{output}");

    let integration = repo.join(".loops/campaigns/camp");
    for file in ["a.txt", "b.txt", "c.txt", "integration.txt"] {
        assert!(
            integration.join(file).is_file(),
            "{file} missing from integration worktree"
        );
    }
    for file in ["a.txt", "b.txt", "c.txt", "integration.txt"] {
        assert!(
            !repo.join(file).exists(),
            "{file} leaked into the main worktree"
        );
    }
    assert_eq!(git(&repo, &["rev-parse", &base]), base_head);
    assert_eq!(
        store.get_ticket("camp/01").unwrap().unwrap().status,
        TicketStatus::Merged
    );
    assert_eq!(
        store.get_ticket("camp/04").unwrap().unwrap().status,
        TicketStatus::Merged
    );

    let history = git(
        &repo,
        &["log", "--reverse", "--format=%s", "integration/camp"],
    );
    let pos = |needle: &str| {
        history
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}: {history}"))
    };
    assert!(pos("loop/01") < pos("loop/03"), "{history}");
    assert!(pos("loop/02") < pos("loop/03"), "{history}");
    assert!(pos("loop/03") < pos("loop/04"), "{history}");
    assert_eq!(
        dispatcher.seen_integration.lock().unwrap().get("camp/04"),
        Some(&true),
        "ticket 04 must start only after 03 is merged"
    );
    assert_eq!(
        dispatcher.seen_integration.lock().unwrap().get("camp/03"),
        Some(&false),
        "ticket 03 must not see a file produced by itself"
    );
}

#[test]
fn partial_escalate_merges_01_keeps_03_blocked_and_prints_aggregate_summary() {
    let (_tmp, repo, base, base_head) = init_repo();
    let branches = BTreeMap::from([
        (
            "camp/01".to_string(),
            branch_commit(&repo, &base, "loop/01", "a.txt", "a\n"),
        ),
        (
            "camp/02".to_string(),
            branch_commit(&repo, &base, "loop/02", "b.txt", "b\n"),
        ),
        (
            "camp/03".to_string(),
            branch_commit(&repo, &base, "loop/03", "c.txt", "c\n"),
        ),
        (
            "camp/04".to_string(),
            branch_commit(&repo, &base, "loop/04", "integration.txt", "done\n"),
        ),
    ]);
    let store = OrchStore::open_in_memory().unwrap();
    create_dag(&store, &repo);
    let dispatcher = FakeDispatcher::new(branches, &["camp/02"]);

    let output = run_campaign(&repo, &store, &dispatcher, true);
    assert!(output.contains("status: needs_decision"), "{output}");
    assert!(output.contains("merged: camp/01"), "{output}");
    assert!(
        output.contains("summary: 1 PASS mergeados, ESCALATE: ticket 02 (gate_failed)"),
        "{output}"
    );
    assert!(output.contains("decision: camp/02"), "{output}");

    // 01 merged, 02 escalated, so the dependent tickets 03 and 04 stay blocked.
    let calls = dispatcher.calls();
    assert!(!calls.contains(&"camp/03".to_string()), "{calls:?}");
    assert!(!calls.contains(&"camp/04".to_string()), "{calls:?}");
    assert_eq!(
        store.get_ticket("camp/01").unwrap().unwrap().status,
        TicketStatus::Merged
    );
    assert_eq!(
        store.get_ticket("camp/02").unwrap().unwrap().status,
        TicketStatus::NeedsDecision
    );
    assert_eq!(
        store.get_ticket("camp/03").unwrap().unwrap().status,
        TicketStatus::Ready
    );
    assert_eq!(
        store.get_ticket("camp/04").unwrap().unwrap().status,
        TicketStatus::Ready
    );

    let integration = repo.join(".loops/campaigns/camp");
    assert!(integration.join("a.txt").is_file());
    assert!(!integration.join("b.txt").exists());
    assert!(!integration.join("c.txt").exists());
    assert!(!integration.join("integration.txt").exists());
    assert_eq!(git(&repo, &["rev-parse", &base]), base_head);
}
