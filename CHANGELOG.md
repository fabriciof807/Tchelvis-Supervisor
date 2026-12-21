# Changelog

All notable changes to Tchelvis Supervisor (binary `tchelvis`, previously `cockpit`) are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Loop guardrails: `NO_PROGRESS` anti-stagnation, consumption budgets (`max_turns`/`max_tokens`/`max_cost_usd`), and opt-in `cycle.diff`.**
  - New `FailureKind::{NoProgress, BudgetExceeded}` (`no_progress` / `budget_exceeded`) with `RunStatus::Escalate` (exit code `3`), persisted in `state.json`, `orch.db`, `report.md`, `inspect`, and `loop stats`. `NoProgress` counts toward `[routing] auto_demote` while `BudgetExceeded` never penalizes a model.
  - Editing stages (`edits = true`) short-circuit immediately with `NO_PROGRESS` if they make no tree changes after a prior `RETRY`/gate failure or revert to any previously rejected tree (`rejected_trees`, carried across `loop resume`).
  - Workflow/stage TOML budgets (`max_turns`, `max_tokens` counting `input_tokens + output_tokens`, `max_cost_usd`) and CLI overrides (`tchelvis loop run --max-turns --max-tokens --max-cost-usd`) enforce pre-stage, mid-turn `--interactive` (closing stdin and reaping the child process), and post-stage limits; `tchelvis loop check` emits a non-blocking warning when `max_cost_usd` covers a stage using `Provider::Agy`.
  - Tool-enabled stages (`diff_only = false`) can declare `"cycle.diff"` in `reads` to receive the incremental `cycle_start_tree..current_tree` diff (with `is_noisy_diff_path` filtering) via `.tchelvis-loop/in/cycle.diff`.
- **Layered `.loops/` fallback across git worktrees (`--git-common-dir`).** Linked worktrees now resolve loop definitions, workflows, roles, gate templates, `models.toml`, and `config.toml` from `<worktree>/.loops/` first and fall back to `<main_repo>/.loops/` (strictly symlink-safe, keeping `runs/`, `workflow-runs/`, `loop-usage/`, and all writes local to the active worktree). `tchelvis loop check` prints non-fatal SHA-256 divergence warnings when an overlapping file differs between the worktree and the main repository, and `tchelvis ticket lint` accepts loops from the main repository.
- **Canonical `loop:` ticket frontmatter key and `--loop` CLI flag.** New tickets rendered via `render_loop_ticket_markdown` emit `loop:` instead of `workflow:`, `patch_ticket_file` preserves `workflow:` in legacy tickets while inserting `loop:` when absent, and `tchelvis ticket create|update` expose `--loop` with `--workflow` kept as a visible alias.
- **Retention & disk hygiene (`keep_last`/`max_age`, `tchelvis loop prune`, orphan detection, disk warnings).** Automatic post-run retention and explicit `tchelvis loop prune` reclaim old or orphaned run directories while keeping durable history in `orch.db`.

### Fixed
- **TUI Board `[l]` launch default and error visibility.** `[l]` on the Board tab now defaults to `"worker-reviewer"` (replacing the non-existent `"implement-gate-review"` fallback), delegates launching to `Spawner`, and captures `stderr` asynchronously (capped at 4 KiB) so early child failures surface in the TUI status bar as `Loop launch failed: <reason>` without blocking rendering.

## [0.5.0] - 2026-12-16

### Added
- **Diff-only L1 reviewer (`diff_only = true`).** Review stages can run without tools (`--tools ""` / `--no-tools` in an empty read-only temp dir for `claude`/`pi`, inline prompt budgets of `80 KiB` for `agy` and `200 KiB` for `stdin` providers) using `-U8` diffs and `CONFIDENCE: HIGH | LOW` verdicts, with a single automatic tool-enabled fallback in workflows without a `critic`. Preflight defers Level-3 probes for cycle 2+ `escalate` models while keeping Level-1 auth checks blocking.
- **Transactional sandboxed `autofix` in `gate` stages.** Command stages accept `autofix = true | false | "<cmd>"` (enabled by default with `gate_retries = 1` in presets) to run offline formatters or `.loops/autofix.sh` inside `bwrap` before checks, rolling back cleanly if out-of-scope files are touched. Editing workers also receive a concise summary of the upcoming deterministic `gate` to avoid duplicating full-suite runs.
- **Lazy conditional `critic` (L2).** Stages support `on_escalate` and `[stages.when]` (`on_low_confidence`, `on_truncated_diff`, `paths`, `min_diff_lines`, `min_diff_files`) plus `[critic].sensitive_paths` in `.loops/config.toml`, skipping `critic` on clean small diffs while preserving sticky re-verification across retries and `loop resume`.
- **Non-destructive silent-stall warnings (`warn_stall_secs`).** Loops stay silent on healthy runs (counting `stderr` and CPU progress as activity) and emit a one-shot, auto-cancelling warning after `warn_stall_secs` (default `300s`, disabled on legacy workflows with `stall_secs <= 300`) in foreground, `loop watch`, and `orch.db` without killing the run.
- **Ticket DAG campaigns (`tchelvis campaign`).** `run`, `status`, `pause`, `resume` and `stop` execute a feature's tickets in dependency waves (up to `max_parallel`, default 2) on a dedicated `integration/<campaign>` worktree, reusing the loop engine and `orch.db` as the source of truth. `[campaign]` and `[campaign.auto_merge]` in `.loops/config.toml` configure `max_parallel`, `integration_prefix`, `auto_resume_tool_timeouts`, `enabled`, `into`, `require` (`gate_green`, `review_approved`, `scope_ok`, `no_conflicts`), `mark_ticket` (`merged`/`done`), `post_merge_gate`, `clean_workspace_on_merge` and `allow_unsandboxed_auto_merge`. Auto-merge is opt-in, never pushes, refuses `main`/`master` and branches outside the integration prefix, and turns conflicts or out-of-scope diffs into `needs_decision`. DAG cycles are rejected before any dispatch.
- **`[[gate.smoke]]` gates that execute the built artifact.** `cmd` checks `expect_exit` and `fail_on_stderr`; `start_cmd` + `health_cmd` starts a service, probes it until healthy and always tears it down (SIGTERM, then SIGKILL). `display = "virtual"` owns an `Xvfb` and exposes only its socket to the sandbox; `scope = "integration_only"` runs only with `loop run --smoke` or a `kind: integration` ticket. A missing capability is `NOT_RUN`, never a silent pass, and `tchelvis doctor` reports the display support.
- **`tchelvis ticket lint [--feature] [--json]`.** Pre-flight validation of `files:` scope conflicts, dependency cycles, missing workflows and ticket frontmatter, plus an advisory suggestion to use a cheaper loop when a small ticket requests a large one and history has a solid `worker-reviewer` PASS record.
- **Durable loop history and multi-project statistics in `orch.db`.** `loop_runs` and `loop_stage_executions` persist history and usage, so `loop stats` works without a git repository and aggregates every project. New filters (`--until`, `--project`, `--campaign`, `--workflow`, `--model`, `--status`, `--failure-kind`), grouping by `project`/`campaign`/`failure_kind`, `--csv`, and `--cost-benefit` (PASS rate, median duration, average cycles and cost per PASS). Legacy `.loops/loop-usage/*.json` reports are imported when present.
- **`tchelvis loop watch [run_id]` and richer reports.** A read-only live view of the active stage, detected tool, heartbeat, `model_timeout`/`tool_timeout_cap` budget with granted extensions, and the last log lines. `loop report`/`loop inspect` gain a chronological timeline and the "Trabalho refeito" counters (command/gate reruns, cache hits/misses, cold builds, cycle retries, resume-chain depth), also aggregated by `loop stats`.
- **Structured interactive sessions (`--interactive`).** LLM stages can run as long-lived line-delimited JSON sessions instead of one-shot PTY calls: `stream-json` (`claude`/`agy`), `rpc` (`pi`) and `acp` JSON-RPC 2.0 (`opencode`). The engine can inject a proactive remaining-time warning mid-turn while keeping the same usage, tool and stop-diagnostic telemetry; `loop check --interactive` validates the protocol.
- **Infrastructure pauses and wave preflight.** Auth, quota, disk, sandbox and network failures are classified as infrastructure, end the run as `PAUSED` and open a scoped latch (`global` or `provider:<name>`) in `orch.db`. A matching dispatch is refused before any workspace, sandbox or model call, a campaign wave pauses instead of failing tickets, and every dispatch checks disk before starting (with the average per-run usage when resuming all paused runs). `tchelvis loop resume --all-paused` revalidates disk, sandbox and provider credentials, clears the verified latches and resumes every paused run.
- **Evidence-based routing.** Stages accept a `ladder` (first entry is the primary model; later entries become automatic cycle escalations) and the opt-in `[routing] auto_demote` policy demotes a primary that accumulates `consecutive_failures` (default 3) non-infrastructure failures within `window_hours` (default 24) to the first approved `fallback` model, with a visible notice in `state.json`/`report.md`.
- **Per-project disk quota, `clean_on_merge` and orphan runs.** `[retention] max_project_size` (`max_project_size_bytes` alias) enforces a quota per project (caches first, then the oldest finished workspace), `clean_on_merge` reclaims a `PASS` workspace when its ticket becomes `merged`/`done`, and `loop list --runs` marks runs whose origin worktree disappeared as `[órfã: worktree ausente]`; `loop du` and `loop clean` keep working on them through `orch.db`.
- **Per-run writable HOME cache overlays (`home_overlay`) and offline command stages (`command_network = false`) in `bwrap` loops.** `[sandbox.bwrap]` in `~/.config/tchelvis/loops.toml` now accepts `home_overlay` (e.g. `[".cargo"]`, disjoint from `home_ro`), mounting each host directory as a read-only lower layer with writes isolated to `<state_dir>/loops/<run-id>/home-overlay` (cleaned up by `tchelvis loop clean`), and `command_network = false` (default `true`) to pass `--unshare-net` on deterministic `command` (gate) stages while keeping network access on agent stages.
- **Workflows (`tchelvis workflow`) and the TUI sub-tab `[1] Workflows`.** The former hidden "pipeline" returns as **Workflow**: loops chained in steps, defined in `.loops/workflows/<name>.toml`, with `list`, `run`, `status`, `resume`, `skip`, `abort` and `stop`, one run at a time per repository, state in `.loops/workflow-runs/<id>/`.
- **TUI UX update.** Tab `[2] Workflows & Loops` with sub-tabs `Workflows`, `Loops` (stage cards) and `Blocks`; new status icons; contextual, clickable action bar; edit modal on `[e]` with `Ctrl+G` for `$EDITOR`; `D` to delete a ticket; `?` window with the key bindings of the current screen; `Runs without ticket` now only in `General`; all UI text in English.
- **New `.loops/` layout.** Loops in `.loops/loops/`, workflows in `.loops/workflows/`, workflow runs in `.loops/workflow-runs/`. Existing repositories need a one-time migration (`docs/migrations/2026-12-loops-layout.md`); the old layout is detected and warned about, with no read fallback.
- **Durable assistant chat history.** The `[3] Assistente` conversation is saved in `orch.db` (table `assistant_messages`: role, text, time, proposed actions and outcome) as one general history of at most 1000 messages (the oldest is deleted when a new one enters) and resumes when the TUI opens, including `/plan` and summarize exchanges (not `tchelvis assistant ask`). The most recent pending action is restored only in the same repository; `A`/`D` record the outcome and `c` also deletes the saved history. The prompt sent to the model is now limited to the last 40 messages / 24,000 characters, with a separator in the chat where older messages stop being sent. A corrupted history shows an error in the status bar and starts a fresh conversation without persistence for that run. Chat text is stored in plain text in `orch.db`.
- **Board project tabs and optional `[[projects]]`.** The Board & Runs tab has one tab per project (repository): the current repo first, the others alphabetical, `General` last for tickets with no `repo_root`. Switch with `Tab` / `Shift+Tab`, `←` / `→` or a mouse click. Projects come from `orch.db` (ticket repos and the repo of each run directory), plus optional `[[projects]] path = "..."` entries in `config.toml`; header counters stay global. Worktrees get their own tab.
- **`agy` consumer-ToS notice in `tchelvis loop run`.** When any stage can run `agy` (primary, `fallback`, `escalate`, or a `--use` override), the run explains that Google's Antigravity FAQ does not support wrapping `agy` in third-party tools on consumer plans and asks `[y/N]` before the preflight or anything else touches `agy`. With `--detach` or without a TTY the run is refused with the same explanation. Set `agy_warning = false` in `~/.config/tchelvis/loops.toml` to skip the question (default `true`; see issue #1).
- **Loop `command` stages, `fallback`, `escalate`, and per-stage `timeout_secs`.**
  - Deterministic `command` stages run `/bin/sh -c <command>` inside the sandbox without LLM credentials or `OPENCODE_API_KEY`, support `on_pass` / `on_fail` transitions and optional `writes` capture (`.log`/`.txt`, redacted and truncated to 64 KiB), skip role `.md` and model probes, and require `loop models confirm` (invalidated on command edits) when defined in the repository.
  - Per-stage/role `fallback` (up to 5 `"<provider>[:<model>]"` entries) automatically retries on infrastructure, quota, auth, or initial-stall errors—never on verdicts or contract violations—while level-2/3 preflight skips `fallback_only` models and level-1 warnings never block `loop run`.
  - Per-stage/role `escalate` ladders (`[{ from_cycle = 2.., use = "..." }]`) swap the primary model from the configured cycle onward without hardcoding presets, recorded via `escalated_from_cycle` / `fallback_from` in `state.json` and summarized under `## Trocas de modelo` in `report.md`.
  - Optional `timeout_secs` (`1..=604800`) overrides `workflow.stage_timeout_secs` on any LLM or `command` stage.
- **Loop stop diagnostics.** A stage the engine cuts (`STALLED`, `STAGE_TIMEOUT`, or `MAX_DURATION`) now records what it was doing in a new `stop` object in `state.json`: last stream event, time since the last output, whether the CLI was still alive, the tools it had open, and the surviving processes named only by kernel `comm` with age, CPU, and whether each started after the last output. The run reason ends with a hint (`ferramenta em execução: bash`, `possível ferramenta em execução: … (processos iniciados depois da última saída)`) and `report.md` gains a `## Etapas interrompidas` section with the same facts. A cut stage no longer reports the misleading `pi terminou sem evento 'agent_settled'`; names are redacted and capped, and no command line, argument, path, or environment is ever stored.
- **Loop `tool_stall_secs`.** New optional workflow key (default `max(1200, stall_secs)`) that lets a stage stay silent while a tool is still open: lower than `stall_secs` is an error and equal turns the extension off. The signal comes from the `claude`, `agy`, and `pi` event streams; `opencode` is unchanged. A stage cut this way records `stop.limit`, `stop.limit_secs`, `stop.tool_signal`, and `tool_silence` in `state.json`, and `report.md` gains the applied-limit line and a `## Silêncio longo de ferramenta` section. Presets and `loop new` write the key, so an older binary rejects those files with "chave desconhecida".
- **Loop sandbox `none` (unsandboxed mode), gated by `allow_unsandboxed`.** `tchelvis loop` can run with no sandbox at all when `~/.config/tchelvis/loops.toml` sets both `kind = "none"` and `allow_unsandboxed = true`; line 1 of `loop result`/`loop status` and `report.md` carry `SEM SANDBOX`, `loop check` names the mode, `loop auth` uses the normal `HOME` logins (`agy` gets the session bus instead of a separate loop login), and the ticket coordinator asks before merging such a run.
- **`to-tickets` skill (`~/.agents/skills/to-tickets/SKILL.md`).** Splits an approved spec into vertical-slice tickets with explicit `blocked_by`, `files`, failing-first acceptance criteria, and a final `integration` ticket (ideas adapted from Matt Pocock's MIT `to-tickets` skill). Installed by `tchelvis setup` under `skills` as one copy in `~/.agents/skills` (linked at `~/.claude/skills/to-tickets` when `~/.claude` exists); asks before replacing a user-owned file, never writes through symlinks, and `tchelvis uninstall` preserves user-modified copies.
- **Loop-backed ticket coordinator in `/orchestration-tchelvis`.** Adds `## Running Tickets with Loops` so a coordinator can run tickets in an isolated `integration/<feature>` worktree via `tchelvis loop run <workflow> --input-file <path> --detach`, merge `PASS` branches whose changed files are inside the ticket's `files` with `git -c core.hooksPath=/dev/null merge --no-ff`, stop on failures or out-of-scope edits, recover state from `loop list --runs` / `loop list --active`, and finish with an independent `tchelvis orch launch` review.
- **Declarative multi-agent loops (`tchelvis loop`, M11 phase A).**
  - Fixed multi-agent TOML workflows (`worker-reviewer-critic`, `designer-worker-reviewer`, `planner-worker-tester-critic`, `fast-worker-reviewer`, plus `tchelvis loop new <name> --stages ...`) running clean headless `claude`, `agy`, and `opencode` (`--standalone`) sessions, exchanging artifacts only through symlink-safe `.tchelvis-loop/{in,out}` directories, snapshotting git via isolated `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`, generating `report.md`, and writing a single wake message to `orch.db` when finished or when the engine dies.
  - CLI subcommands: `init`, `new`, `list [--runs]`, `check <workflow> [--live] [--use ...]`, `models [<workflow>|set|confirm]`, `auth [login <cli>]`, `run`, `status [--json]`, `result`, `logs [--stage]`, `report`, `stop`, and `clean [--yes]` (exit codes: `0` PASS, `1` ERROR, `2` usage, `3` ESCALATE, `4` CANCELLED; 5-line `stdout` on `result` and non-verbose `run`).
  - **Safety & operational notes:**
    - **The loop never merges or pushes:** it creates an isolated clone and commits final work only to a local `loop/<workflow>-<run-id>` branch, leaving the user's checkout and `.gitignore` untouched.
    - **`auto_approve_in_sandbox` must be turned on by the user:** `~/.config/tchelvis/loops.toml` defaults to `false`, is never read from the repository, and refuses to run workflows until explicitly set to `true`.
    - **`bwrap` shares the network and localhost:** `bubblewrap` is the default sandbox (no silent fallback) and isolates the filesystem, `$HOME`, PID, IPC, and UTS namespaces, while network access, `localhost` services, and abstract sockets remain shared (`inherited` requires a container marker; `incus` is planned).
    - **Three-level preflight without spending tokens every time:** `run` verifies each distinct `provider:model` pair across all stages via free sandboxed CLI checks (`claude auth status`, `agy models`, `opencode models --standalone`), recent salted-identity evidence (`~/.local/state/tchelvis/loops/model_evidence.json`, `0600`, updated on stage success and invalidated per failing pair), and lean `Reply with exactly: OK` probes only when needed. Global `[preflight]` configures `mode = "auto" | "always" | "free"` and `valid_hours = 1..=168`; `check` previews without tokens, `check --live` probes all and renews evidence, and `report.md` renders verification methods separately from loop totals.
    - **Pi stages (M11 phase B, host validation pending):** a workflow stage may now use `pi`, restricted to the managed install at `~/.pi/agent/bin/pi` (any other `pi` on `PATH` is refused with a clear message). Stages run print mode with a JSON event stream (`--no-session --offline --no-approve --no-extensions --no-skills --no-mcp --no-prompt-templates --no-themes`), take the prompt from `stdin`, keep the model in `provider/id` form with an optional `:thinking-level` suffix, and read turns, tokens, cache hits, cost, and errors from the stream itself.
    - **Pi credentials stay inside the agent directory:** `bwrap` mounts only the launcher, install, Node runtime, `auth.json`, `models-store.json`, and `models.json` from `~/.pi/agent` (never `settings.json`, `AGENTS.md`, extensions, or sessions), and `inherited` points `PI_CODING_AGENT_DIR` at a scratch directory with symlinks to those three files. `OPENCODE_API_KEY` is never forwarded to `pi`, and `check` warns that a pi stage can read every credential in `~/.pi/agent/auth.json`.
    - **Pi preflight, auth, and identity:** the free check is `pi --offline --list-models` plus one `pi auth check --provider <p> --json --no-refresh` per provider in use, each provider becomes its own account identity (salted hash of `auth.json` metadata and the installed version), `tchelvis loop auth` lists `pi`, and `tchelvis loop auth login pi <provider>` runs `pi auth login <provider>`.
    - **An exported `OPENCODE_API_KEY` is visible to every program started from that shell:** `tchelvis` never stores or reads keys from the OpenCode database and forwards `OPENCODE_API_KEY` solely to `opencode` stages and probes via environment while redacting it from state, reports, and errors—though exporting it in your shell exposes it to any program launched from that shell.
- **Configurable supervisor `[guardrails]` (M10).**
  - Optional `[guardrails]` table in `~/.config/tchelvis/supervisor.toml` (`allow_commands`, `deny_commands`, `deny_paths`, `allow_tools`, `builtin_read_only`, `builtin_build_test`, `llm_auto_reply`), reloaded on every watcher tick and parsed independently from other settings.
  - Fixed decision order (`floor` → `deny_*` → built-ins / `allow_*` → LLM) with an immutable safety floor (also refusing dot-segment globs such as `cat .e*`).
  - Invalid `[guardrails]` tables (unknown keys, wrong types, invalid `deny_*` entries, unreadable files, broken TOML) stop all automatic replies; invalid `allow_*` entries are ignored with warnings.
  - **CLI & Doctor:** `tchelvis supervisor rules [--json]` and dry-run `tchelvis supervisor rules test` (`<command> [--tool <name>]` or `--screen <file> [--msg <text>] [--kind <kind>]`, exit codes `0`/`1`/`2`), plus a `guardrails` check in `tchelvis doctor`.
  - **Observability:** deciding `rule_id` is recorded in `supervisor_events.jsonl` and displayed in the Herdr Desktop mod's **Log** view (`Regra: <rule_id>`).
- **Multi-line daily tasks & external editor.**
  - **CLI:** `tchelvis task add --edit` opens `$VISUAL` / `$EDITOR` (falling back to `nvi` then `vi`) pre-filled with any positional draft; empty saved text cancels cleanly. Human list output (`task list`, `home`) displays the first line plus `…(+N linhas)`, while `--json` keeps full titles.
  - **Herdr mod:** the task input wraps across lines (`Shift+Enter` inserts a newline, `Enter` saves), a `✎` button opens `tchelvis task add --edit` in a new terminal tab and clears the draft once the task appears, and task rows render full multi-line titles and full project tags without truncation.
- **Daily task tag menu.** Clicking the `📁 <tag>` pill opens a wrap-able menu listing `Geral` first followed by all Home projects instead of cycling one by one.
- **Supervisor fallback model (M1b, phase 1 API).**
  - When the managed `llama.cpp` container fails to start or fails `/health` on 2 consecutive ticks with active sessions, evaluation switches automatically to a configured OpenAI-compatible API model until the user chooses to return (`Voltar ao principal` / `▶ Load LLM` / `tchelvis supervisor fallback off`), or stops on `Unload LLM` / zero-idle.
  - **CLI:** `tchelvis supervisor fallback {status,set,key,models,off,clear}`. Keys saved via stdin go to `~/.config/tchelvis/fallback_api_key` (`0600`) and are never written to `supervisor.toml`, snapshots, audit entries, or logs; shared runtime state lives in `~/.local/state/tchelvis/supervisor_fallback.json`.
  - Intentional restarts (Load, model/GPU switch, CPU/GPU bench) never trigger it: probes are ignored during a 300 s start grace, and failures seen by several processes count once per poll interval. A fallback host typed without a scheme defaults to `https://`.
  - **Herdr mod:** active fallback shows `● LLM: <model> (Fallback)` in warning tone; the **Supervisor model** card splits into `PRINCIPAL (local)` (with `falhou` badge while active) and `FALLBACK (API)` with endpoint entry, `/v1/models` picker (`Trocar`), and `Voltar ao principal`.
- **Multi-agent orchestration & delegator mode (`tchelvis orch`, M6).**
  - **CLI:** `tchelvis orch` subcommands (`run-create`, `launch`, `send`, `ask`, `reply`, `check`, `status`, `retry`, `stop`, `release`) coordinate worker agents in isolated git worktrees backed by `orch.db`.
  - **Delegator mode:** the supervisor wakes the coordinator via pointer delivery when a worker finishes (`worker_done`), with strict caller fencing, deduplicated completion notices, and fallback to `tchelvis orch check`.
  - **Setup:** `tchelvis setup` installs the `/orchestration-tchelvis` skill across supported agents.
- **Read-only Supervisor Chat (M8).**
  - **CLI:** `tchelvis chat ask` answers read-only questions about live agents and daily tasks using the effective supervisor model, delimited read-only context, and a shared local model slot lock (so supervisor evaluations defer instead of timing out).
  - **Herdr mod:** **Chat** tab in the drawer with starter prompts, auto-scroll, focus on open, elapsed wait indicator, markdown answers, retry/edit, copy, and open-agent buttons.
- **Durable supervisor event log & Log view.**
  - `supervisor_events.jsonl` (2 MB cap, one rotation) records auto-replies, blocked replies with reasons, alerts, evaluations (decision, latency, model), evaluation errors, mode changes, LLM load/unload, GPU toggles, and operator responses with redacted details.
  - **CLI & Herdr mod:** `tchelvis supervisor log [--json] [--limit] [--kind] [--agent]` and a **Log** view (`Log do supervisor`) in the drawer with kind badges, expandable details, agent selection, and filters (`Tudo`/`Acoes`/`Alertas`/`Avaliacoes`/`Erros`).
- **In-app Update card in Doctor.** `tchelvis update --check --json` reports current/latest version, commit, and channel source; the Doctor tab adds an `Atualização` card with update trigger, progress, and restart reminder.

### Changed
- **`FailureKind` is closed and `DISK_LOW` is now `PAUSED`.** Non-`PASS` runs record one of `tool_timeout`, `model_timeout`, `stalled`, `scope_violation`, `gate_failed`, `review_rejected`, `infra` or `cancelled` in `state.json`, `loop result`/`inspect` and the history tables. Disk and other infrastructure trouble ends the run as `PAUSED` with exit code `5` (the historical `DISK_LOW` code); legacy `state.json` files still load.
- **`loop init` distinguishes local from global setup.** The default (and `--local`) initializes only `<repo>/.loops/` and warns when the global config is missing; `--global` creates or verifies `~/.config/tchelvis/loops.toml` (`0600`) and also initializes the repository when inside a git repo.
- **Timeouts are split by cause and can follow the ticket.** `model_timeout` is the model budget (the older `stage_timeout_secs`/`timeout_secs` names remain read aliases), `tool_timeout_cap` is the hard ceiling while a tool is open (`tool_extension_slice` sizes each extension), and a ticket `expected_build` widens the tool ceiling and scales `max_duration_secs` proportionally.
- **Ticket scope uses full globs and shared context is first-class.** `files:` accepts `**`, `*`, `?` and character classes for scope checks and parallel overlap detection; an out-of-scope diff ends with `failure_kind = scope_violation` plus the offending `diff`/`stat` and a suggested pattern. `_common.md` and sibling files with `kind: context` are injected into every stage of a `--ticket` run and are never indexed as tickets.
- **Ticket status is monotonic.** A loop finishing after its ticket already reached `merged`, `done` or `cancelled` no longer regresses the ticket.
- **`loop list` and `loop clean` regain their history.** `loop list --runs` is scoped to the current project unless `--all` is given; `loop clean` removes run directories but keeps history and branches, and `loop clean --purge` removes the records (and legacy usage exports).
- **`loop stats` reads `orch.db` instead of the per-repository usage directory**, keeping the legacy import as a compatibility path.
- **Board: `Runs Avulsos` replaced by `Runs without ticket`, per project.** Runs without a linked ticket now appear in the tab of their repository (latest 10 per project) or in `General` when the run directory is outside `<repo>/.loops/runs/<id>`. `l` / `x` only act on the current repository (`read-only outside the current repository` elsewhere); `n` and `r` act on the repo of the active tab (`General` tickets exist only in `orch.db`), and `e` always uses the ticket's own `repo_root`. Legacy tickets with an empty `repo_root` move to `General` and become read-only for `l` / `x`; reassign one by placing its `.md` under `.loops/tickets/` of the right repo and running `r` or `tchelvis ticket sync` there.
- **TUI tab `[2]` is now `Loops`, with sub-tabs `[1] Loops` and `[2] Blocks`.** Pipelines are no longer shown anywhere in the TUI while they are in development (the pipeline format and parser are kept). Keys `1`/`2` switch sub-tabs and `3` is ignored inside the tab. `loop` and `tickets` `--help` texts now say "loop" instead of "workflow", and a new `GLOSSARY.md` defines block, loop, workflow and pipeline. Nothing persisted changes: `.loops/workflows/`, `tchelvis loop run <name>` and the ticket `workflow:` field keep working.
- **Board ticket detail header is leaner.** The header is now exactly two lines, `<id> <title>` and the workflow in a muted color (`(default)` when unset); the `Status:` line and `Workflow:` label are gone, and long text is truncated with `…` instead of wrapping.
- **Board `s` opens a status selector.** The blind status cycle is gone: `s` now opens a modal (↑/↓ or j/k, Enter confirms, Esc cancels) with `backlog`, `ready`, `needs_decision (blocked)`, `done` and `cancelled`; each choice is written to `orch.db` and the ticket frontmatter. `running`, `merged` and `failed` are not manual targets, and a ticket whose loop run is `RUNNING` cannot be changed until the loop is stopped.
- `loop status`, `loop result` and `loop report` run from the caller terminal acknowledge a finished loop's end notice, so no pointer follows a result already read.
- A loop's end notice waits 30 s before its pointer is sent; a pointer whose oldest message is 5 min or older says how old it is.
- `loop run` no longer prints the pi credentials note (`loop check` still does).
- The Fleet card of a loop shows its active stage and cycle (e.g. `worker: pi · 1/3`, then the final status) instead of the run id; the parent's active-children line uses the same text.
- **Compact Fleet cards.** Two lines at about half the height: state, agent icon, project and status; then branch, summary and the PR or issue. The terminal address moved to the Inspector title and shows on a card only when two would look the same. Permission requests and blocked or active children keep their own line.
- **Host-matched API keys for `openai-compatible`.** Provider environment variables are now matched against the target host (`openai.com` → `OPENAI_API_KEY`, `openrouter.ai` → `OPENROUTER_API_KEY`, `deepseek.com` → `DEEPSEEK_API_KEY`, `opencode.ai` → `OPENCODE_API_KEY`); an `OPENAI_API_KEY` is no longer sent to non-OpenAI hosts. Explicit `TCHELVIS_LLM_API_KEY` (and `TCHELVIS_FALLBACK_API_KEY` / key file for fallback) still take precedence.
- **Loop discovery and stopping ergonomics (`tchelvis loop`).** Foreground `loop run` prints `RUN_ID: <id>` to `stderr` upon registration (keeping 5-line `stdout`), `loop list --active` filters to live active runs (`Nenhum loop em execução.` when empty), and `loop stop [run_id]` accepts an optional ID that auto-selects when the current git repository has a single active loop (never crossing repositories).
- **Herdr mod UI & navigation (M2).** Replaced emoji with theme-tinted Lucide icons, consolidated navigation to the single top-bar view switcher (with the drawer header showing the active view's icon, name, and subtitle), and switched text fields to native `Input`/`Textarea` with cursor-aware editing.

### Fixed
- **Smoke gate teardown is bounded.** `Xvfb` spawn attempts are capped and the killed process group is waited for, so a failed smoke cannot leak a display server or a service port.
- **Interactive cancel cleanup.** Cancelling an interactive session now closes stdin, drains the remaining output, reaps the child and keeps the interrupted error redacted.
- **Campaign dispatches are validated before detaching.** `campaign run` rejects DAG cycles and invalid refs before starting, exports `TCHELVIS_CAMPAIGN_ID` to loops, and `stop_active_loops` only considers `RUNNING` dispatches.
- **Paused runs are protected from retention.** `on_finish` and GC never reclaim a `PAUSED` run, even when it exceeds a total-size or per-project quota.
- **Git LFS files in loop workspaces.** With the LFS filter configured only in the repository's .git/config, agents saw pointer files. The checkout now applies the validated LFS filter and reads objects only from the local LFS store; a run is refused before cloning, with a hint to run git lfs fetch, when an object is missing (or when a pointer is not canonical), and the repository's .lfsconfig no longer affects the checkout.
- **The agent's .lfsconfig no longer steers the engine.** Snapshot and restore ran git-lfs outside the sandbox with the workspace's .lfsconfig, so an agent could make the engine contact an address of its choice or leave pointers; the engine now overrides those settings.
- **Daemon no longer republishes `cockpit.snapshot` in a loop.** The `doc` event produced by its own `doc.set` counted as a change and triggered a new refresh and publish (about 13 writes per second, about 1 MB/s of disk writes in `herdr-core`). Events of that doc are now ignored, and a snapshot whose content is unchanged (apart from `published_at`) is written at most every 30 s.
- **Separate `agy` login for loops.** A desktop `agy` moves a renewed login to the system keyring and deletes its token file, so loops lost the account after a while. `tchelvis loop auth login agy` now keeps a login of its own in `<state_dir>/loops/agy-login` (`bwrap` replaces only agy's data directory; `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`), preferred over the default file in the `bwrap` sandbox and mounted read-only. `loop auth` and preflight errors share one hint.
- **Claude evidence for logins that report no account in the sandbox.** When `claude auth status` shows no email, organization or expiry there, the credential file's metadata (never its content) identifies the account, so a recent successful call is reused instead of probing on every run.
- **Live loop terminal visibility without supervisor/orch interference.** Detached loop terminals (`--name loop-<RUN_ID>`, falling back once without `--name` only on explicit pre-creation name rejection) now appear as `working` with their `RUN_ID` in `tchelvis status` and the Herdr mod (`hc attach` clients stay hidden), while `supervisor` and `orch` reconciler ignore `cockpit.loop_run` terminals.
- **Cleaned loop runs reporting (`loop clean`).** After `loop clean`, missing run directories report `os registros da execução '<id>' foram removidos (loop clean)` with registered status across `report`, `logs`, `status` (text and additive JSON `records_removed: true`), and `result` (5 lines), while existing directories without `state.json` continue reporting that the engine never started.
- **Supervisor read-only fast path hardened.** Automatic approval now refuses a single `&`, any `$`, parentheses, brace expansion, truncated commands, quoted or escaped sensitive paths, options that run programs or write files (`rg --pre`, `rg --hostname-bin`, `git … --output`, `--ext-diff`, `--textconv`) and unquoted leading globs for `rg`/`git`. Shell tools are never taken for `Read`, a description or the last line of a multi-line command is never taken for the command, and an unreadable `approve …` message never falls back to the screen. Permission menus without a readable message are only answered when the whole request is visible and a single line can be the command.
- **`orch launch --agent` respects shell quoting.** The agent string is split like a POSIX shell, so `--agent "agy --model 'GPT-OSS 120B (Medium)'"` passes the model name as one argument (it used to be cut at every space, which forced a wrapper script). Unbalanced quotes fail at `agent_preflight`, and recovery hints quote a multi-word agent so the printed `launch` command can be pasted back.
- **Pending prompt found by screen structure.** The supervisor now reads Claude Code's permission dialog from its top rule instead of a fixed last-8-lines window (the dialog is taller, so a destructive command shown in it was alerted as `normal` instead of `critical`), and destructive detection for Action Cards also checks hc's `status.msg`. Other agents still use the last 8 lines, cut after an earlier answered prompt.
- **LLM sees the current request apart from earlier output.** The evaluation payload sends `pending_prompt` and `earlier_output` instead of one `recent_hc_output` block, and the model is told to decide only on the current request.
- **Fallback model names from an unnamed llama-server.** A `llama-server` started without `--alias` lists its model as a file path (`/models/<blob hash>`); the fallback picker, card and `(Fallback)` pill now show the local model's name when the hash matches a scanned model, `modelo sem nome · <8 hex>` otherwise. The id sent to the server is unchanged.
- **Supervisor model card overlap.** Model rows put size/source details under the name; `Hide` / `Delete` no longer squeeze the name over them.
- **Daily task tag pill vs saved tag.** When no explicit tag is chosen, the pill now defaults to the active Space only if it is a Home project (otherwise `Geral`) and falls back to `Geral` if a chosen project disappears, ensuring the saved `--project` always matches the displayed pill (`Geral` never passes `--project`).
- **Supervisor command vetting before LLM auto-reply.** Affirmative LLM auto-replies on prompts naming a shell command are sent only if the command passes the read-only or build/test allowlist (no chaining or redirection); otherwise they become an operator alert. The blocklist also adds `dd`, `mkfs`, `mv`, `shutdown`, `reboot`, `kill -9`, `chown`, `truncate`, `curl|sh`, `wget|sh`, and `> /` redirections.
- **Read-only fast path priority.** The fixed read-only rule now runs for every blocked session in a tick before any LLM evaluation starts, and screens are re-read after LLM calls so stale prompts are not answered.
- **Orchestration & ticket coordinator reliability.** `orch launch` preflights the agent on `PATH`, reuses an empty active run when `--run` is omitted, and cleans up dead terminals and clean worktrees on failure while reporting IDs and retry commands; pointer delivery routes by terminal status (`idle` vs `done`) off the daemon loop with per-target exponential backoff; and the ticket coordinator only offers teams whose `check` passes.
- **Daemon & Herdr mod data flow.** Fixed `hc events` partial-line loss across cancelled `select!` polls, waited for a connectable socket in `ensure_daemon_running`, unified `refresh_and_publish_snapshot`, and replaced fixed IPC sleeps with bounded refresh waits; fixed the Herdr mod reading `context.issue`, `context.ci`, runbook `matched_reason`, and `{Evaluating: id}` status from the Rust snapshot; and surfaced the CLI's stopped message (`container-only` vs `LLM off`) with smaller-model-friendly prompt formatting in the Chat tab.

## [0.2.0] - 2026-11-16

First tagged release, and the first published as `tchelvis` binaries (`x86_64` and `aarch64` musl).

### Added
- **Read-only fast path for permission prompts.** Trivial read-only requests are approved by a fixed rule, without the LLM:
  - `ls`, `cat`, `head`, `tail`, `wc`, `pwd`, `rg`, `grep`, `git status|diff|log|show`, and `Read` of a single file;
  - no shell metacharacters and no sensitive paths;
  - the request is read from `hc`'s status message (the real Claude Code menu), the prompt line, or the line above it;
  - the key is `1` on Claude's "1. Yes" menu, or `y` on `[y/N]` prompts. Claude's "always allow" and "auto mode" options are never chosen.
- **Durable auto-reply audit log.** Every auto-reply that was sent is appended to `auto_replies.jsonl` next to the state file, with its source (`fixed_rule` or `llm`). It survives closed terminals.
- **Hide and delete supervisor models (M1c).**
  - **CLI:** `tchelvis supervisor model hide|unhide|rm`, and `model list --all` to show hidden models.
  - **`model rm`** handles plain files and shards, Hugging Face cache entries (shared blobs are preserved), and Ollama models. It refuses protected models (effective, fallback, or loaded) and asks for `--yes` when stdin is not interactive.
  - **Herdr mod:** Hide/Show and Delete actions in the Supervisor model card. Delete asks for a second click.
- **Fleet child tree.** Child terminals are nested under their parent (`├`/`└`). The parent shows a `⚠ N` badge, and a blocked child pulls its group into "Needs".
- **CPU vs GPU benchmark.**
  - **CLI:** `tchelvis supervisor bench [--runs N] [--json] [--last]` measures the supervisor's real evaluation request on CPU and then on GPU (prompt tok/s, generation tok/s, eval time; median after a warm-up). It restores the previous container state afterwards.
  - **Herdr mod:** a "CPU vs GPU benchmark" card in the Doctor tab, with live progress and the last saved result.
- **GPU backend detection.** `gpu_backend = auto|cuda|vulkan|rocm`:
  - NVIDIA uses CUDA;
  - AMD and Intel use Vulkan (`/dev/dri`);
  - ROCm is available by forcing it in config.

  Before this, the GPU mode only worked on NVIDIA.
- **Self-updater & release pipeline (M5a):**
  - `tchelvis update [--channel stable|nightly] [--check] [--no-setup] [--force]` downloads the release archive from GitHub Releases, verifies its `.sha256` checksum, atomically replaces the binary, and runs `tchelvis setup --set-default-layout`.
  - `install.sh`: POSIX shell installer supporting `--channel stable|nightly` and `--dir`.
  - GitHub Actions release workflow (`.github/workflows/release.yml`) building static `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` binaries for `nightly` (pushes to `main`) and stable `v*` tags, with per-asset `.sha256` and combined `SHA256SUMS`.
  - Dual licensing under `MIT OR Apache-2.0` (`LICENSE-MIT` and `LICENSE-APACHE`).
- **Supervisor model selection (M1).** Pick a GGUF model already on the machine for the `llama.cpp` container, without downloading anything new.
  - **Discovery:** scans the Ollama store, the Hugging Face / llama.cpp / LM Studio caches, and folders from `[llm_container] model_dirs` or `COCKPIT_MODEL_DIRS`.
  - **Filter:** by parameter count (`≤2B / ≤4B / ≤8B / All`, default ≤4B). Embedding and projector models are hidden.
  - **CLI:** `cockpit supervisor model list|set|filter|reset`.
  - **Persistence:** the choice is written into `supervisor.toml` (`[llm_container] model_id`), preserving comments. Switching while loaded recreates the container (`cockpit.model_id` label).
  - **Herdr mod:** a picker card opens from the top-bar LLM pill or the Inspector's LLM card.
- **Agent-facing install guide** (`docs/agent-install.md`) and an `llms.txt` index, so AI agents given the repository URL can detect installed components and install only what is missing (e.g. just the LLM container).
- **Managed `llama.cpp` supervisor LLM container** (`6a38eee`)
  - **Container runtime:** auto-detected in the order Kiri, Podman, Docker. Override with `[llm_container] runtime` or `COCKPIT_CONTAINER_RUNTIME`.
  - **Container:** named `cockpit-supervisor-llm`, running `ghcr.io/ggml-org/llama.cpp:server` (or `:server-cuda` with GPU offload), served on `127.0.0.1:11435`.
  - **Model source, in order:** `model_path`, then `hf_repo` (cached in `~/.cache/cockpit/llama.cpp`), then the GGUF blob of an existing Ollama download.
  - **Explicit lifecycle:**
    - New `cockpit supervisor load` starts the container and waits for `/health`.
    - `unload` stops it.
    - Background ticks never start it.
    - It stops automatically after `idle_unload_secs` with no active sessions.
  - **Configuration:** new `[llm_container]` table (`mode = auto|on|off`) and `COCKPIT_LLM_CONTAINER`. With the container mode off, the existing HTTP backends work as before.
  - **Status fields:** the supervisor snapshot and `cockpit doctor` now report `llm_managed`, `llm_runtime`, and `llm_container_state`.
  - **Herdr mod:**
    - A single **Load LLM ⇄ Unload LLM** button.
    - New disabled and starting states in the LLM pill.
    - **Poll Now** loads the LLM first when it is stopped.
- **AI account usage** (`aeb76e7`, `69c6d19`): `cockpit usage [--json] [--detect]` integrates `ai-usagebar`.
  - In the mod, a **Usage** button on the bottom bar, left of Home, opens a compact AI Usage popover with one tab per provider.
  - The popover shows quota and elapsed-time bars, a reset countdown, and refresh, detect, open-TUI, and login actions.
- **GPU offload toggle** (`2ce7dc3`): `cockpit supervisor gpu <on|off> [--no-warm]` and a clickable `num_gpu` pill. The choice is persisted in `~/.local/state/cockpit/supervisor_gpu`; `COCKPIT_ALLOW_GPU` still takes precedence.
- **LLM memory usage** (`2ce7dc3`): `llm_ram_bytes` / `llm_vram_bytes` in the supervisor snapshot, shown in the LLM pill (e.g. `1.1 GB VRAM · 0.2 GB RAM`).
- **Home overview** (`58213b9`): Home panel with KPI cards, Daily Tasks (`cockpit task add|list|toggle|remove|clear-done`), Projects in Development (live Herdr Spaces plus git status), and Immediate Attention cards (`cockpit home [--json]`).
- **More LLM backends** (`4c842ec`): `llama.cpp`, LM Studio, and OpenAI-compatible APIs (OpenRouter, OpenAI, Groq, Gemini, DeepSeek), selected with `llm_backend` / `COCKPIT_LLM_BACKEND`. API keys are read from `COCKPIT_LLM_API_KEY`, `OPENAI_API_KEY`, or `OPENROUTER_API_KEY`.
- **Live LLM health** (`d414a7a`): connection and model status in the top bar, Home, Doctor, and `cockpit doctor`.

### Changed
- **Breaking — Rename `cockpit` → `tchelvis` (M5a):**
  - Binary renamed to `tchelvis` (package version bumped to `0.2.0`).
  - Directories moved to `~/.config/tchelvis`, `~/.local/share/tchelvis`, `~/.local/state/tchelvis`, and `~/.cache/tchelvis/llama.cpp`.
  - Environment variable prefix changed from `COCKPIT_*` to `TCHELVIS_*` (`TCHELVIS_LLM_CONTAINER`, `TCHELVIS_CONTAINER_RUNTIME`, `TCHELVIS_LLM_BACKEND`, `TCHELVIS_LLM_HOST`, `TCHELVIS_LLM_MODEL`, `TCHELVIS_LLM_API_KEY`, `TCHELVIS_ALLOW_GPU`, `TCHELVIS_JIRA_TOKEN`, `TCHELVIS_LINEAR_TOKEN`, `TCHELVIS_SLACK_TOKEN`).
  - Managed LLM container renamed to `tchelvis-supervisor-llm`; Herdr Desktop mod/layout renamed to `tchelvis`; systemd unit renamed to `tchelvis.service`; agent plugins renamed to `tchelvis.js`. (`cockpit.*` `hc` labels remain readable.)
  - **No automatic migration:** uninstall `cockpit` (`cockpit uninstall --purge`), remove any old `cockpit-supervisor-llm` container, and rename `COCKPIT_*` variables in your shell rc files to `TCHELVIS_*` before installing `tchelvis`.
- `supervisor.toml` may now contain only some keys. Missing keys fall back to defaults instead of the whole file being ignored, and parse errors are logged.
- **Project renamed** to **Tchelvis Supervisor**. The GitHub repository moved to `fabriciof807/Tchelvis-Supervisor` and is now public; the README was rewritten in English around the container setup (`fb01886`).
- **Default supervisor model** is now `lfm3:1.7b` (previously `qwen2.5:1.5b-instruct`). Evaluations run with `think: false` for fast CPU responses (`4c842ec`, `0c5c727`).
- **Action Card policy** (`2ce7dc3`):
  - Only agents actually blocked on a prompt can raise a card.
  - `Critical` urgency is reserved for destructive commands detected deterministically; `Critical` suggested by the LLM is downgraded to `Normal`.
  - Stale cards are cleared on the next tick.
  - Forbidden-command matching respects word boundaries.
- **Top bar** (`7a8c17b`):
  - The supervisor pill shows only `Idle`, `Paused`, `Evaluating`, or `Watching (N)`.
  - The mode switcher and the Poll Now / LLM buttons stay fixed in the center.
- **Herdr mod design** (`56f11ae`, `58213b9`): aligned with the landing-page design, with multi-theme GPUI support and better readability.

### Fixed
- **Supervisor auto-reply policy**, hardened over ten rounds of host testing:
  - The LLM never approves a permission request; only the read-only fast path may. An LLM reply on a permission menu becomes an operator alert.
  - Auto-replies type only single keys: `y`/`n` (only on yes/no prompts), a menu number, or Enter. Free text becomes an alert.
  - Questions (`kind=question`) are never auto-answered. A blocked agent with a visible prompt and an LLM `NO_OP` raises an alert.
  - Blocked agents are evaluated first (oldest first), with at most `max_evals_per_tick` evaluations per tick (default 1).
  - A failed `hc send` is logged, shown as the card's error, and labelled `AUTO_REPLY_FAILED`; it no longer counts as a reply.
  - When a guardrail turns an LLM reply into an alert, the card says `[Sugestão da LLM não enviada]`. Stray CJK characters from small models are removed from card text.
- **Fleet attach:** the attach tab uses the terminal address, not its name (terminals created by agents have no name). A click focuses a pane only if it is in the current list; otherwise it attaches.
- **LLM pill:** Hugging Face cache models show the snapshot name instead of the blob hash.
- **Host test fixes** (`50db329` and the following commit):
  - **Antigravity (`agy`) detection:** agy sessions are recognized as agents instead of plain shells.
  - **Supervisor LLM evaluations:** they now finish:
    - `-np 1` gives a single slot with the whole context;
    - free-text fields are length-limited and `max_tokens` is set to 384;
    - evaluation errors are shown in the Inspector instead of being dropped.
  - **Blocked agents:** they show a **Pending prompt** card that does not depend on the LLM:
    - Approve / Deny / Open in Semi-Auto, only Open in Alert Only / Paused;
    - destructive prompts cannot be approved, and the new `cockpit supervisor respond` refuses them server-side.
  - **Container runtime:** in auto mode, the next runtime is tried when the first fails (e.g. broken rootless Podman), and the one that worked is remembered.
  - **Fleet cards:** show the agent's icon.
  - **Clicking a background session:**
    - a live session now opens an attach tab whenever it has no visible pane, including `hc run --bg` sessions;
    - a finished session opens its transcript.

    The Inspector shows which path the click took.
- **Background agents:** clicking a `herdr-core` session that has no pane now attaches it in a new tab. `herdr-core attach` / `hc attach` clients are no longer listed as duplicate agents (`27ad04e`).
- **Agent list:**
  - Plain shells left behind after an agent exits are no longer shown as agents.
  - Finished terminals are normalized to `Done`/`Error` instead of staying `Blocked` or `Working`.
  - Idle sessions no longer trigger LLM evaluations (`3adf6b3`).
- **Supervisor auto-replies** (`0c5c727`):
  - Background-agent selection was fixed.
  - Auto-replies use `hc send --force` and reset the agent's `cockpit.*` status labels.
- **Providers and setup** (`d414a7a`):
  - The provider status field was fixed.
  - `hc connect` terminal discovery was fixed.
  - The hooks `PATH` and state handling were fixed.
- **Mod rendering:**
  - The invalid `transparent` color was replaced with a theme background token (`df32ab8`).
  - Vertical text clipping in previews was fixed (`60b2e87`).

## [0.1.0] - 2026-11-13

Initial import (`1d2563c`).

### Added
- Single Rust binary `cockpit` containing the CLI, a Unix Domain Socket daemon (`cockpit daemon`), the Ratatui TUI (`cockpit tui`), and the Herdr Desktop mod and `cockpit` layout.
- **Attention-first Fleet Queue:**
  - Tracks live `hc` terminal states and `OSC 7501` agent hooks.
  - Pins `blocked` agents (`auth` > `permission` > `question`) to the top and rolls blocked subagents up to their parent session.
  - Groups sessions into `Needs You` / `Active` / `Done`.
- **Read-only context correlation:**
  - Sources: GitHub PRs and CI, GitLab MRs, Jira and Linear tickets, Slack threads, and local `RUNBOOK.md` runbooks.
  - Inputs: each agent's worktree, branch, commit subject, and `cockpit.*` labels.
- **Durable FSM Supervisor:**
  - Watches sessions deterministically and evaluates blocked agents with a local Ollama model (CPU-only `num_gpu: 0`, auto-unload after 180 s idle).
  - Modes: Semi-Auto, Alert Only, Paused.
  - Operator Action Cards, a per-agent loop breaker, and an Auto-Reply Audit Log.
  - State persisted in `~/.local/state/cockpit/supervisor_state.json`.
- CLI commands `status`, `watch`, `inspect`, `label`, `daemon`, `supervisor …`, `setup`, `doctor`, and `uninstall [--purge]`.

[Unreleased]: https://github.com/fabriciof807/Tchelvis-Supervisor/compare/v0.5.0...main
[0.5.0]: https://github.com/fabriciof807/Tchelvis-Supervisor/compare/v0.2.0...v0.5.0
[0.2.0]: https://github.com/fabriciof807/Tchelvis-Supervisor/compare/1d2563c...v0.2.0
[0.1.0]: https://github.com/fabriciof807/Tchelvis-Supervisor/tree/1d2563c
