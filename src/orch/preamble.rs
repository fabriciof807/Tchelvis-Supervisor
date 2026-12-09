pub fn build_dispatch_preamble(
    run_id: &str,
    task_id: &str,
    dispatch_id: &str,
    parent_terminal: &str,
    depth: i32,
    task_prompt: &str,
) -> String {
    format!(
        "[TCHELVIS ORCHESTRATION WORKER CONTRACT]\n\
         Run ID: {run_id} | Task ID: {task_id} | Dispatch ID: {dispatch_id} | Parent: {parent_terminal} | Depth: {depth}/2\n\
         \n\
         Mandatory Rules:\n\
         1. Report `worker_done` exactly once per dispatch, only after all implementation and verification are complete (never send a preliminary `worker_done` followed by another), and then stop immediately (take no further turns unless woken by a coordinator directive):\n\
            - When your task is complete, report back and stop immediately with no further turns:\n\
              tchelvis orch send --type worker_done --outcome succeeded --dispatch-id {dispatch_id} --body \"<concise summary of changes and verification>\"\n\
            - If you fail or cannot complete the task, report failure and stop immediately with no further turns:\n\
              tchelvis orch send --type worker_done --outcome failed --dispatch-id {dispatch_id} --body \"<failure reason>\"\n\
         2. If you need clarification from the coordinator, ask and then end your turn immediately (never poll or sleep):\n\
            tchelvis orch ask --dispatch-id {dispatch_id} --question \"<question>\"\n\
         3. If you receive a `[tchelvis] You have N orchestration message(s)...` pointer, run:\n\
            tchelvis orch check --run {run_id}\n\
         \n\
         [TASK PROMPT]\n\
         {task_prompt}"
    )
}

pub const ORCH_SKILL_NAME: &str = "orchestration-tchelvis";

pub fn orchestration_skill_file_markdown() -> String {
    format!(
        "---\n\
         name: {ORCH_SKILL_NAME}\n\
         description: Delegate work to parallel child coding agents, sandboxed multi-agent loops, and chained workflows over multiplexer terminals (Herdr, tmux, or custom runtimes) using Tchelvis (`tchelvis orch`, `tchelvis loop`, `tchelvis workflow`). Use when orchestrating multi-agent tasks, running tickets in isolated git worktrees, and waking automatically on completion without polling.\n\
         ---\n\
         \n\
         {}",
        orchestration_skill_markdown()
    )
}

pub fn orchestration_opencode_command_markdown() -> String {
    format!(
        "---\n\
         description: \"Orchestrate parallel child agents, sandboxed loops, and workflows with Tchelvis (`tchelvis orch`, `tchelvis loop`, `tchelvis workflow`)\"\n\
         ---\n\
         \n\
         {}\n\
         \n\
         User request: $ARGUMENTS\n",
        orchestration_skill_markdown().trim_end()
    )
}

pub fn orchestration_skill_markdown() -> &'static str {
    r#"# Tchelvis Multi-Agent Orchestration (`tchelvis orch`, `tchelvis loop`, `tchelvis workflow`)

Tchelvis provides event-driven parent-child agent orchestration, sandboxed multi-agent loops, and chained workflows over multiplexer terminals (Herdr `hc` by default, `tmux`, or TOML profiles via `[runtime]` / `TCHELVIS_RUNTIME`), backed by a local SQLite store (`orch.db`) and the on-demand `tchelvis daemon`. Run `tchelvis doctor` to verify the active runtime, daemon, hooks, and installed skills; use `tchelvis tui` for the interactive board, workflows/loops, and assistant dashboard.

## Coordinator Workflow

1. **Quick one-shot launch** (creates a run bound to the active multiplexer pane—`$HC_TERMINAL_ID`, `$TMUX_PANE`, `$TCHELVIS_PANE_ID`, `$ZELLIJ_PANE_ID`, or `$TERN_PANE`, or explicit `--caller`—when `--run` is omitted, preflights the agent binary on `PATH`, creates the task, and spawns the worker):
   ```bash
   tchelvis orch launch --agent claude --title "Implement JWT" --prompt "Implement X..." --worktree new-child
   ```
   `--agent` takes a preset (`claude`, `claude-code`, `codex`, `gemini`, `opencode`, `pi`, `agy`, `antigravity`) or a full command, split with shell quoting: `--agent "agy --model 'GPT-OSS 120B (Medium)'"`. `agy`/`antigravity` get `-i` added so the prompt is read; a wrapper script with another name does not.
2. **Or build a multi-task DAG explicitly**:
   ```bash
   tchelvis orch run-create --title "Feature or refactor title"
   tchelvis orch task-create --run <run_id> --id task_a --title "Step A" --prompt "Implement X..."
   tchelvis orch task-create --run <run_id> --id task_b --title "Step B" --prompt "Verify X..." --deps task_a
   tchelvis orch dispatch --run <run_id> --task task_a --agent claude --worktree current
   ```
3. **End your turn immediately (Never Poll!)**:
   - Do **not** run `sleep`, wait commands, or terminal-read loops waiting for workers.
   - `tchelvis daemon` monitors child panes and automatically injects a single-line `[tchelvis] You have N orchestration message(s) in run <run_id>...` pointer when a worker finishes (`worker_done`), asks a question (`ask`), blocks on a prompt (`3000ms`), or stops silently (`1500ms` post-turn safety net). Delivery uses native guarded send on Herdr or core guarded send + the OSC 7501 status shim (`tchelvis exec`) on other multiplexers, only when `idle` or `done` (never while `working`, `blocked`, `error`, or `unknown`).
4. **Check your inbox when woken (or if no pointer arrives)**:
   - When woken by a `[tchelvis]` pointer, or if no pointer arrives and the user asks for results, run:
   ```bash
   tchelvis orch check --run <run_id>
   ```
5. **Reply to worker questions or message a running worker**:
   ```bash
   tchelvis orch reply --question-id <q_id> --body "Your answer here"
   tchelvis orch send --to dispatch:<dispatch_id> --body "Follow-up directive"
   ```
6. **Inspect run status and release finished workers (opt-in)**:
   ```bash
   tchelvis orch status --run <run_id>
   tchelvis orch release --dispatch-id <dispatch_id> [--force]
   ```
   - `release` closes the worker terminal and removes a `--worktree new-child` checkout (refusing dirty or unmerged worktrees unless `--force` is passed). Even with `--force`, `release` **keeps** the `orch/<run_id>/<task_id>` branch so unmerged commits are preserved; delete it manually with `git branch -D orch/<run_id>/<task_id>` when no longer needed.

## Recovery Path (`send -> retry -> stop`)

**Silence is never proof of exit.** A worker terminal returning to an idle prompt without sending `worker_done` may simply be waiting for follow-up input, paused after a partial turn, or dead. Inspect `tchelvis orch status --run <run_id>` and follow this recovery order:

1. **`send` (live worker needs a nudge or new instruction)**:
   ```bash
   tchelvis orch send --to dispatch:<dispatch_id> --body "Follow-up instruction"
   ```
   Delivers immediately when the worker is live and `idle` or `done` (via native guarded send on Herdr or core guarded send on other multiplexers), or queues for delivery when busy, recording a `directive` in `orch.db`. Rejected if the worker terminal is already `finished` (use `retry` for retryable dispatches such as `stopped`, `failed`, or `needs_review`; if the dispatch already `completed`, launch a new task with `tchelvis orch launch --run <run_id> ...`).
2. **`retry` (worker stopped, failed, errored, or stalled)**:
   ```bash
   tchelvis orch retry <dispatch_id>
   ```
   Closes the old terminal if needed, marks the prior attempt `superseded`, cancels open questions, and launches a fresh dispatch for the same task (reusing any existing `--worktree new-child` checkout) while respecting the 3-failure circuit breaker. `completed` and `superseded` dispatches cannot be retried.
3. **`stop` (cancel an active or runaway worker cleanly)**:
   ```bash
   tchelvis orch stop <dispatch_id>
   ```
   Closes the worker terminal, marks the dispatch `stopped`, cancels open questions, and returns the task to a retryable state without incrementing `failure_count` and without deleting dirty or unmerged worktrees.

## Worker Rules

When spawned or attached as an orchestrated worker, follow the `[TCHELVIS ORCHESTRATION WORKER CONTRACT]` in your prompt:
- Report completion and stop immediately (no further turns unless woken by a coordinator directive): `tchelvis orch send --type worker_done --outcome succeeded --dispatch-id <dispatch_id> --body "<summary>"`
- Report failure and stop immediately (no further turns): `tchelvis orch send --type worker_done --outcome failed --dispatch-id <dispatch_id> --body "<reason>"`
- Ask a blocking question (then end your turn immediately): `tchelvis orch ask --dispatch-id <dispatch_id> --question "<question>"`

## Declarative Multi-Agent Loops (`tchelvis loop`)

A **loop** is a repeatable cycle of blocks (`planner` -> `worker` -> `gate` -> `reviewer` -> `critic`) defined in `.loops/loops/<name>.toml`. Run it headlessly in one background multiplexer terminal and wake once on completion:

```bash
tchelvis loop check <loop> [--live] [--use stage=cli[:model]]
tchelvis loop run <loop> "Implement and verify X..." --detach
# End your turn; when `[tchelvis] You have N orchestration message(s)...` wakes you:
tchelvis orch check --run loop_<RUN_ID>
tchelvis loop result <run_id> [--json | --yaml]
```

Useful inspection, recovery, and maintenance commands:
```bash
tchelvis loop inspect [run_id] [--json]
tchelvis loop logs [run_id] [--stage <id>] [--json]
tchelvis loop resume <run_id> [--extra-cycles N | --max-cycles M] [--from-stage <stage>] [--use ...] [--note "..." | --note-file <path>] [--detach]
tchelvis loop stats [--since <date>] [--by workflow|provider|model] [--json]
tchelvis loop clean [run_id] [--yes]
```

Key flags & notification behavior:
- **`loop run` options:** `<loop>` is optional when `--ticket` or `--input-file` defines `workflow:`. Supports `--caller <terminal>` / `TCHELVIS_CALLER` (under `--detach`, falls back to multiplexer env), `--from-head`, `--from-ref <ref>`, `--strict` (default `dirty_tree_policy = "ignore_paths"` ignores `.loops`, `.work`, `.tickets`, `AGENTS.md`), `--max-cycles <N>`, `--use stage=cli[:model]`, `--gate-cmd <cmd>`, and `--commit-on-pass`.
- **Resuming vs branching:** `loop resume <run_id>` creates a new immutable `run_id` reusing the saved branch and artifacts from `ESCALATE`, `ERROR`, `STALLED`, or `CANCELLED` runs (refuses `PASS`; to build on a `PASS` branch, run `tchelvis loop run <loop> ... --from-ref <branch>`).
- **Wake-up suppression:** end notices wait 30 s before the daemon injects a pointer; reading `loop status`, `loop result`, or `loop report` from the caller terminal auto-acknowledges the notice.

Operational limits and guarantees to know before launching or advising a user:
- **Never merges or pushes:** the loop commits only to a new local `loop/<loop>-<run-id>` branch and never touches the user's checkout or `.gitignore`.
- **`auto_approve_in_sandbox` must be turned on by the user:** `~/.config/tchelvis/loops.toml` ships with `auto_approve_in_sandbox = false`; `tchelvis loop run` refuses until the user explicitly sets it to `true`.
- **Loops with `agy` need `agy_warning = false` to run detached:** `tchelvis loop run` asks `[y/N]` before any stage that can run `agy` (Google's consumer terms do not support wrapping `agy` in third-party tools) and refuses under `--detach`; only the user may turn the notice off in `loops.toml`.
- **Sandbox modes (`bwrap` | `inherited` | `none`):** `bwrap` (`bubblewrap`) is the default sandbox (no silent fallback; blocks outside filesystem writes/reads and clean-mounts `$HOME`, while network access, `localhost` services, and abstract sockets remain reachable). `inherited` trusts an already-isolated container/environment. `none` requires explicit opt-in (`allow_unsandboxed = true`) and marks outputs with `| SEM SANDBOX`.
- **Three-level preflight before creating a workspace or terminal:** prior to creating anything, `run` runs free sandboxed CLI checks across supported loop providers (`claude`, `agy`, `opencode`, and managed `pi` at `~/.pi/agent`), reuses recent valid `model_evidence.json` entries (12 h default; invalidated on stage failure or binary/account/sandbox change), and sends lean `Reply with exactly: OK` probes only when needed (`[preflight]` supports `mode = "auto" | "always" | "free"` and `valid_hours = 1..=168`; `check --live` probes and renews all). Repo-defined model choices also require prior confirmation (`tchelvis loop models confirm <loop>` when running with `--detach` or non-interactively).
- **An exported `OPENCODE_API_KEY` is visible to every program started from that shell:** `tchelvis` never saves keys to disk; inside the loop it forwards `OPENCODE_API_KEY` only to `opencode` stages and probes, though exporting it in an interactive shell exposes it to any child process spawned from that shell.

## Chained Workflows (`tchelvis workflow`)

A **workflow** chains multiple loops sequentially in `.loops/workflows/<name>.toml` (one active workflow per repository at a time, running on `workflow/<name>-<run-id>` with state in `.loops/workflow-runs/<id>/`):

```bash
tchelvis workflow list
tchelvis workflow run <name> [--background]
tchelvis workflow status <run_id> [--json]
tchelvis workflow resume <run_id> [--prompt "..." | --prompt-file <path>]
tchelvis workflow skip <run_id> | abort <run_id> | stop <run_id>
```

If `tchelvis workflow run` or `tchelvis tui` reports `old .loops layout detected` (pre-2026-12 layout where loops lived in `.loops/workflows/`), migrate once following `docs/migrations/2026-12-loops-layout.md` (`scripts/migrate-loops-layout.sh`).

## Running Tickets with Loops

- **Unified Board & Sync (`orch.db`):** Index `.loops/tickets/<feature>/NN-<slug>.md`, `.tickets/`, and legacy `tickets/T-*.md` with `tchelvis ticket sync`, and manage tickets via `tchelvis ticket list [--json]`, `tchelvis ticket show <id>`, `tchelvis ticket create`, and `tchelvis ticket update`.
- **Context:** Read only ticket frontmatter and the 5 lines of `tchelvis loop result <RUN_ID>` (or `tchelvis loop result <RUN_ID> --json` / `--yaml` for compact structured receipts). Never read diffs or implementation files, never edit code, and never run the project's build or tests (the final integration ticket runs them in the sandbox).
- **One upfront approval:** Show the ticket list with each ticket's team, the branch `integration/<feature>`, and `max_concurrent` (default 2 in `loops.toml`), and ask once to create a dedicated worktree and merge there:
  ```bash
  git -c core.hooksPath=/dev/null -c core.fsmonitor=false worktree add -b integration/<feature> <worktree_path>
  ```
  Never touch `main` and never push.
- **Worktree preflight:** Run all loop commands from inside the worktree using each ticket's absolute path. Before the first launch, run `tchelvis loop list` and `tchelvis loop check <loop>` there; if a loop/team is missing or model confirmation is pending, stop and ask. Never edit `loops.toml`.
- **Team:** Use the ticket's `workflow:` frontmatter field (which selects the **loop** in `.loops/loops/*.toml`), or pick from the 4 default presets (all with a deterministic `gate` right after `worker`): `worker-reviewer` as the default efficient pattern (`implement -> gate -> reviewer`, optionally customized with `gate_retries` and cycle-2 `escalate`), `worker-reviewer-critic` (adds an architectural `critic` audit), `planner-worker-reviewer` (design/plan before implementing), or `worker` (`implement -> gate` only). Only offer teams whose check passes: before asking for approval, run `tchelvis loop check <loop>` in the repository, and where it fails (for example, no model for a role) propose another team and say why. Models come from config; the reviewer must not be weaker than the worker.
- **Launch:** Pick `ready` tickets whose `blocked_by` are all `merged`/`done` and whose `files` do not overlap active tickets, up to `max_concurrent`. Run:
  ```bash
  tchelvis loop run <loop> --ticket <feature>/<id> --detach
  # or: tchelvis loop run <loop> --input-file <abs_ticket_path> --detach
  ```
  `<loop>` may be omitted when the ticket defines `workflow:`. Any `gate_cmds` in frontmatter (or `--gate-cmd`) are injected into the gate stage, optional `domain:` skills are loaded on demand, and `orch.db` links `active_loop_run_id`, cycle/stage/verdict, and macro frontmatter transitions (`status: running`, `needs_decision`, `failed`). Repeat for every eligible ticket, then end your turn. If the launch fails, set that ticket back to `ready` (`tchelvis ticket update <id> --status ready`). Refused by the concurrency limit while one of your loops is active: wait for its wake-up. Refused with none of yours active, or for any other reason: stop and report it.
- **On wake-up (one per loop):** Run `tchelvis orch check --run loop_<RUN_ID>` and `tchelvis loop result <RUN_ID>`. On `PASS`, list the changed names in the worktree with `git diff --name-only --no-renames HEAD...<branch>` (`<branch>` is the `BRANCH:` line; the `ARQUIVOS:` line is shortened when long).
  - Line 1 ends with `| SEM SANDBOX`: the loop ran without a sandbox, so its agent could have rewritten this result. Do not merge yet: show the ticket, `RUN_ID` and `BRANCH`, and ask the user. On yes, apply the rules below; on no, set `status: failed`.
  - Every name inside the ticket's `files`: run `git -c core.hooksPath=/dev/null -c core.fsmonitor=false merge --no-ff <branch>` in the worktree, set `status: merged`, launch the tickets it unblocked, and end your turn.
  - `BRANCH: (nenhuma)`: the ticket needed no change; nothing to merge, set `status: merged`.
  - A name outside `files`, or any `.gitattributes` or `.gitmodules` (they can run programs during a merge): do not merge; stop and ask the user.
  - Other status or merge conflict (undo with `git merge --abort`): inspect diagnostics with `tchelvis loop inspect <RUN_ID> --json` (resumable non-`PASS` runs can be continued with `tchelvis loop resume <RUN_ID> --detach` if the user wants), set `status: failed`, launch nothing new, wait for active loops, and report in the user's language in at most 6 lines (ticket, `RUN_ID`, report).
- **Finish:** When deterministic `command` gates and an adversarial `reviewer` already passed across the tickets (including integration), the final independent review is optional; reserve `tchelvis orch launch` (outside your context) for high-risk or cross-cutting changes, and if launched tell the reviewer to only read and never run the project's code: it is not in the sandbox. Then report in the user's language; merging into `main` is the user's decision.
- **Lost session:** Rebuild state from ticket frontmatter, `tchelvis loop list --runs`, and `tchelvis loop list --active`. Check `tchelvis loop status <RUN_ID>` for `running` tickets (if `running` has no `run_id`, inspect `tchelvis loop list --active`; if unclear, ask) before any new launch.
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_dispatch_preamble_contains_contract_and_prompt() {
        let preamble = build_dispatch_preamble(
            "run_01",
            "task_a",
            "disp_01",
            "t1",
            1,
            "Implement JWT validation and run cargo test.",
        );
        assert!(preamble.contains("[TCHELVIS ORCHESTRATION WORKER CONTRACT]"));
        assert!(preamble.contains(
            "Run ID: run_01 | Task ID: task_a | Dispatch ID: disp_01 | Parent: t1 | Depth: 1/2"
        ));
        assert!(preamble.contains(
            "tchelvis orch send --type worker_done --outcome succeeded --dispatch-id disp_01"
        ));
        assert!(preamble.contains(
            "tchelvis orch send --type worker_done --outcome failed --dispatch-id disp_01"
        ));
        assert!(preamble.contains("stop immediately"));
        assert!(preamble.contains("no further turns"));
        assert!(preamble.contains("tchelvis orch ask --dispatch-id disp_01"));
        assert!(preamble.contains("tchelvis orch check --run run_01"));
        assert!(preamble.contains("[TASK PROMPT]\nImplement JWT validation and run cargo test."));
    }

    fn assert_skill_documents_subcommands(skill: &str) {
        assert!(skill.contains("description:"));
        for subcmd in [
            "launch",
            "run-create",
            "task-create",
            "dispatch",
            "check",
            "reply",
            "status",
            "release",
            "send",
            "retry",
            "stop",
            "ask",
        ] {
            assert!(
                skill.contains(&format!("tchelvis orch {subcmd}")),
                "skill markdown missing `tchelvis orch {subcmd}`"
            );
        }
        assert!(skill.contains("tchelvis orch send --to dispatch:"));
        assert!(skill.contains("send -> retry -> stop"));
        assert!(skill
            .to_ascii_lowercase()
            .contains("silence is never proof of exit"));
        assert!(skill
            .to_ascii_lowercase()
            .contains("if no pointer arrives and the user asks for results"));
    }

    #[test]
    fn test_orchestration_skill_markdown_documents_subcommands() {
        let skill = orchestration_skill_markdown();
        for subcmd in [
            "launch",
            "run-create",
            "task-create",
            "dispatch",
            "check",
            "reply",
            "status",
            "release",
            "retry",
            "stop",
            "--to dispatch:",
            "worker_done",
            "ask",
            "send -> retry -> stop",
        ] {
            assert!(
                skill.contains(subcmd),
                "skill markdown missing subcommand {subcmd}"
            );
        }
        assert!(skill
            .to_ascii_lowercase()
            .contains("silence is never proof of exit"));
        assert!(skill
            .to_ascii_lowercase()
            .contains("if no pointer arrives and the user asks for results"));
        assert!(skill.contains("no further turns"));
        assert!(skill.contains("git branch -D orch/<run_id>/<task_id>"));
    }

    #[test]
    fn test_orchestration_skill_file_markdown_has_frontmatter_and_subcommands() {
        let skill = orchestration_skill_file_markdown();
        assert!(skill.starts_with("---\n"));
        assert!(skill.contains("name: orchestration-tchelvis"));
        assert_skill_documents_subcommands(&skill);
    }

    #[test]
    fn test_orchestration_opencode_command_markdown_has_frontmatter_and_subcommands() {
        let command = orchestration_opencode_command_markdown();
        assert!(command.starts_with("---\n"));
        assert!(command.contains("description: \"Orchestrate parallel child agents"));
        assert!(command.ends_with("User request: $ARGUMENTS\n"));
        assert_skill_documents_subcommands(&command);
    }

    #[test]
    fn orchestration_skill_documents_running_tickets() {
        let skill = orchestration_skill_markdown();
        let idx = skill
            .find("## Running Tickets with Loops")
            .expect("missing '## Running Tickets with Loops' section");
        let section = &skill[idx..];
        assert!(
            section.lines().count() <= 70,
            "section has {} lines, expected <= 70",
            section.lines().count()
        );
        for needle in [
            "integration/<feature>",
            "git -c core.hooksPath=/dev/null -c core.fsmonitor=false worktree add",
            "--input-file",
            "--detach",
            "loop_<RUN_ID>",
            "git -c core.hooksPath=/dev/null -c core.fsmonitor=false merge --no-ff",
            "git merge --abort",
            "status: running",
            "status: merged",
            "status: failed",
            "end your turn",
            "tchelvis loop list --active",
            "max_concurrent",
            "ARQUIVOS",
            "BRANCH: (nenhuma)",
            "git diff --name-only --no-renames HEAD...<branch>",
            ".gitattributes",
            ".gitmodules",
            "any other reason",
            "never run the project's code",
            "Only offer teams whose check passes",
            "never push",
            "worker-reviewer",
            "planner-worker-reviewer",
            "gate_retries",
            "escalate",
            "--json",
            "--yaml",
            "`worker`",
            "tchelvis orch launch",
            "optional",
            "| SEM SANDBOX",
            "could have rewritten this result",
            "ask the user. On yes, apply the rules below",
        ] {
            assert!(
                section.contains(needle),
                "Running Tickets with Loops section missing '{needle}'"
            );
        }
        let lower = section.to_ascii_lowercase();
        assert!(!lower.contains("sleep"), "section must not contain 'sleep'");
        assert!(!lower.contains("--yes"), "section must not contain '--yes'");
    }

    #[test]
    fn unsandboxed_rule_comes_before_merge_rule() {
        let skill = orchestration_skill_markdown();
        let idx = skill
            .find("## Running Tickets with Loops")
            .expect("missing '## Running Tickets with Loops' section");
        let section = &skill[idx..];
        let rule = section
            .find("| SEM SANDBOX")
            .expect("missing the unsandboxed wake-up rule");
        let merge = section
            .find("merge --no-ff <branch>")
            .expect("missing the merge rule");
        assert!(
            rule < merge,
            "the '| SEM SANDBOX' rule must come before the merge rule"
        );
    }

    #[test]
    fn orchestration_skill_documents_runtime_agnostic_loops_and_workflows() {
        let skill = orchestration_skill_file_markdown();
        assert!(
            !skill.contains("Tchelvis M6"),
            "skill should not reference legacy 'Tchelvis M6'"
        );
        for needle in [
            "TCHELVIS_RUNTIME",
            "tchelvis exec",
            "tchelvis doctor",
            "tchelvis loop resume",
            "tchelvis loop inspect",
            "tchelvis loop logs",
            "tchelvis loop stats",
            "--from-ref",
            "--commit-on-pass",
            "TCHELVIS_CALLER",
            "inherited",
            "worker-reviewer-critic",
            "tchelvis workflow list",
            "tchelvis workflow run",
            "tchelvis workflow status",
            "tchelvis workflow resume",
            "tchelvis workflow skip",
            "old .loops layout detected",
            "tchelvis ticket show",
            "tchelvis ticket create",
        ] {
            assert!(skill.contains(needle), "skill markdown missing '{needle}'");
        }
    }
}
