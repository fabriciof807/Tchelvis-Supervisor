# Roadmap — Tchelvis (TUI-First v2)

Direction, milestone order, and dependencies. Behavior details and acceptance criteria for each
milestone belong in its own spec/plan when the milestone starts.

_Last updated: 2026-12-21_

## Dependency graph

```
M5a Rename to `tchelvis` + release pipeline ──► M5b Packages: AUR · Homebrew (Linux)

M6 Multi-agent orchestration (`tchelvis orch`)
 └─► M12 v2 Pruning & Slim Daemon (`tchelvis daemon`, `TerminalRuntime`)
      ├─► M11 Declarative multi-agent loops (`tchelvis loop`)
      ├─► M13 Unified Tickets + DAG (`tchelvis ticket`)
      │    └─► M14 Interactive Ratatui TUI (`tchelvis tui`)
      ├─► M15 On-Demand LLM Assistant (`tchelvis assistant` + TUI tab)
      └─► M16 Multiplexer-agnostic terminal runtime (`Multiplexer`, `command` backend)
```

Tchelvis v2 centers on three local-first pillars backed by a single SQLite WAL store (`orch.db`)
and an on-demand relay daemon (`tchelvis daemon`): **Orchestrator & Loops** (`M6`, `M11`),
**Unified Tickets & TUI** (`M13`, `M14`), and **On-Demand LLM Assistant** (`M15`).

## Milestones

| # | Milestone | Depends on | Status |
| :-- | :-- | :-- | :-- |
| M5a | Rename to `tchelvis` + release pipeline | — | **Done** — `v0.2.0` published 2026-11-16 |
| M5b | Distribution: AUR, Homebrew (Linux) | M5a | On demand (external user demand) |
| M6 | Delegator mode: multi-agent orchestration (`tchelvis orch`, [design](docs/designs/m6-orchestration.md)) | — | **Implemented** |
| M11 | Declarative multi-agent loops (`tchelvis loop`, [design](docs/superpowers/specs/2026-11-23-loop-engine-design.md)) | M12 | **Delivered through `v0.5.0` + dogfood-worktrees**; `loop-guardrails` next; `codex` / `--continue` / `incus` optional |
| M12 | v2 Pruning & Slim Daemon (TUI-first architecture) | M6 | **Done** |
| M13 | Unified Tickets + DAG (`tchelvis ticket` in `orch.db`) | M12 | **Done** — reliability additions + canonical `loop:` key delivered |
| M14 | Interactive Ratatui TUI (`tchelvis tui`) | M13, M11 | **Done** |
| M15 | On-Demand LLM Assistant (`tchelvis assistant` + `[3] Assistant` tab) | M13, M14 | **Phase A & B Done** (single 1000-message SQLite history); sessions deferred (`t-250541`); compaction/multi-client frozen |
| M16 | Multiplexer-agnostic terminal runtime ([design](docs/superpowers/specs/2026-12-07-multiplexer-agnostic-runtime-design.md)) | M6, M12 | **Phases 1–4 Implemented**; experimental profiles planned; native `tmux` Rust backend frozen |

---

### M5a — Rename to `tchelvis` + release pipeline (Done)
- **Rename (D1):** binary/package `cockpit` → `tchelvis` across CLI, `setup`/`uninstall`, agent
  hooks, env prefix (`TCHELVIS_*`), and docs. Keeps `cockpit.*` `hc` labels readable.
- **Release pipeline:** SemVer (`0.2.0` first post-rename release), git tags, `CHANGELOG.md`,
  GitHub Actions building Linux `x86_64`/`aarch64` binaries with checksums (D2), `install.sh`, and
  `tchelvis update`.

### M5b — Distribution: AUR, Homebrew (Linux) (Planned)
Users install the `tchelvis` binary through a package manager, then run `tchelvis setup`.
- **AUR:** `tchelvis-bin` from release artifacts; optionally a `tchelvis` source package.
- **Homebrew (Linux):** a tap (`fabriciof807/homebrew-tap`) with a Linux-only formula.
- **Docker image:** deferred (D3).

### M6 — Delegator mode & multi-agent orchestration (Implemented)
Event-driven parent-child agent orchestration (`tchelvis orch`) over Herdr (`hc`) terminals.
Design: [M6 spec](docs/designs/m6-orchestration.md).
- **CLI (`tchelvis orch`):** `launch`, `run-create`, `task-create`, `dispatch`, `send`, `ask`,
  `reply`, `retry`, `stop`, `check`, `status`, `release`, and `skill`. Workers are spawned via
  `hc run --bg --no-notify --outlive-parent` (or attached to existing terminals) with an
  auto-generated `[TCHELVIS ORCHESTRATION WORKER CONTRACT]` preamble and `--request-id` idempotency
  receipts.
- **Durable SQLite mailbox (`orch.db` in WAL mode):** Tracks `runs`, `tasks` (composite
  `PRIMARY KEY (run_id, id)` with automatic `pending -> ready` / `blocked` DAG propagation and
  3-failure circuit breaking), fenced `dispatch_contexts`, `messages`, `question_threads`, and
  `mutation_receipts`.
- **Atomic guarded pointer delivery (`OrchDeliveryCoordinator` in `tchelvis daemon`):** Serializes
  single-line pointer wakeups via `hc send --if idle <terminal> "<pointer>"`, coalescing concurrent
  child messages and retrying after 30s (`MAX_DELIVERY_ATTEMPTS = 3`).
- **Deterministic safety net (`OrchReconciler` in `tchelvis daemon`):** Synthesizes escalations when
  a worker returns to its prompt without `worker_done`, exits/errors out, or remains `blocked` on a
  prompt.

### M11 — Declarative multi-agent loops (Phase A & B core + reliability campaign delivered; remaining Phase B & Incus planned)
Chained loops are now **Workflows** (`tchelvis workflow`, formerly the hidden "pipeline"), stored in
`.loops/workflows/`; loops moved to `.loops/loops/` ([migration](docs/migrations/2026-12-loops-layout.md)).
`tchelvis loop`: a fixed engine runs headless worker/reviewer/critic and deterministic `command`
stages from TOML loops inside a mandatory sandbox (`bwrap` default, `inherited` inside
containers, `none` unsandboxed behind `allow_unsandboxed = true`, `incus` planned), exchanging files
through symlink-safe `.tchelvis-loop/{in,out}` directories. Design:
[loop engine spec](docs/superpowers/specs/2026-11-23-loop-engine-design.md).
- **Operational guarantees & security:**
  - Never merges or pushes (commits only to a local `loop/<name>-<run-id>` branch).
  - `auto_approve_in_sandbox` must be enabled in `~/.config/tchelvis/loops.toml`.
  - `bwrap` keeps `/` read-only and binds only the cloned run workspace writable.
  - Preflight probe per distinct `provider:model` pair before starting; `OPENCODE_API_KEY` is passed
    only via env and redacted from logs.
  - `kind = "none"` (`allow_unsandboxed = true`) stamps `SEM SANDBOX` on status/result/report.
- **Implemented in Phase B:**
  - `pi` stage provider (`~/.pi/agent`, `pi -p --mode json`, narrowed credentials in scratch
    `PI_CODING_AGENT_DIR`).
  - `command` stages, provider/model `fallback`, cycle-based `escalate`, and per-stage
    `timeout_secs` ([design](docs/superpowers/specs/2026-11-30-loop-command-fallback-escalate-design.md)).
  - Multi-check gates with `expect_fail`, rich `PassedGate`, deterministic pipeline runner with
    auto-commit and pause/resume, and default presets (`worker-gate-review`, `spec-feature`,
    `tchelvis setup --default-loops`).
  - Efficiency & usage reports: passed gates injected into read-only prompts, ANSI-stripped
    `command` capture, local `gate_retries`, `.loops/loop-usage/<run-id>.{md,json}`
    ([design](docs/superpowers/specs/2026-12-01-loop-efficiency-top3-design.md)).
  - Batch 2: diff noise filter (`--stat` for lockfiles/generated files), structured
    `loop result --json|--yaml`, and `loop stats`
    ([design](docs/superpowers/specs/2026-12-02-loop-phase-b-batch2-design.md)).
  - Configurable `dirty_tree_policy` (`ignore_paths` | `strict` | `from_head`), `.loops/config.toml`
    overrides, `--strict` / `--from-head`, ticket binding (`--ticket <id>`), repeatable `--gate-cmd`,
    and cycle-aware artifact validator.
- **Reliability campaign (waves 1–4) delivered:**
  - **Setup & commands.** `loop init` distinguishes `--local` (default) from `--global`; `loop list
    --all` covers every project and orphan runs; `loop watch` follows a running loop; `loop resume
    --all-paused` retakes infrastructure pauses; `loop clean --purge` also removes `orch.db` records.
  - **Failure model.** Closed `FailureKind` in `state.json`; `DISK_LOW` unified into `PAUSED` (exit
    code `5`); auth/quota/disk/sandbox/network failures open scoped pause latches, block new
    dispatches and pause campaign waves; each dispatch checks disk before starting.
  - **Timeouts & sessions.** `model_timeout` separated from `tool_timeout_cap`
    (`tool_extension_slice`), ticket `expected_build` widens the tool ceiling, and `--interactive`
    drives `stream-json` / `rpc` / `acp` structured sessions with mid-turn warnings.
  - **History & cleanup.** Durable `loop_runs`/`loop_stage_executions` in `orch.db`, multi-project
    `loop stats` with filters, `--json`/`--csv` and `--cost-benefit`, per-project
    `max_project_size`, `clean_on_merge`, orphan-run management and `loop du`/`loop gc`.
  - **Orchestration.** `tchelvis campaign` (`run`/`status`/`pause`/`resume`/`stop`) executes ticket
    DAGs in waves on `integration/<campaign>`, with the opt-in `[campaign.auto_merge]` policy and
    safe merge prerequisites.
  - **Quality gates.** Evidence-based routing (`ladder`, opt-in `[routing] auto_demote`) and
    cost-benefit stats; `[[gate.smoke]]` with `cmd` or `start_cmd`+`health_cmd`,
    `fail_on_stderr`, owned `Xvfb` and `scope`; report timeline and "Trabalho refeito" counters.
  - **Tickets.** Full globs in `files:`, `tchelvis ticket lint`, `_common.md` / `kind: context`
    shared context injection and the monotonic status guard.
- **Delivered in `v0.5.0` & post-`v0.5.0` dogfooding:**
  - **Loop Efficiency (`v0.5.0`):** `diff_only` L1 reviewers, transactional sandboxed `autofix`,
    lazy conditional `critic` (`on_escalate` / `[stages.when]` / `[critic].sensitive_paths`), and
    non-destructive `warn_stall_secs` warnings.
  - **Persistent caches & retention (`v0.5.0` + post-`v0.5.0`):** `BuildCacheConfig` /
    `[sandbox.bwrap] home_overlay` + `command_network = false`, `keep_last`/`max_age` retention,
    `tchelvis loop prune`, orphan detection, and disk warnings.
  - **Worktree & dogfooding polish:** layered `.loops/` fallback via `--git-common-dir` with
    non-fatal divergence warnings in `loop check`, canonical `loop:` ticket frontmatter key and
    `--loop` CLI flag (keeping `--workflow` alias), and `[l]` in the TUI Board defaulting to
    `"worker-reviewer"` with non-blocking `stderr` failure reporting.
  - **Loop guardrails ([design](docs/superpowers/specs/2026-12-19-loop-guardrails-design.md)):**
    `FailureKind::{NoProgress, BudgetExceeded}`, anti-stagnation `NO_PROGRESS` short-circuit with
    `rejected_trees` continuity across `loop resume`, per-stage/per-workflow/CLI consumption budgets
    (`max_turns`, `max_tokens`, `max_cost_usd` with mid-turn `--interactive` cutoff and `agy` check
    warnings), and opt-in `cycle.diff` for tool-enabled stages.
- **Active next items:**
  - **Optional / on-demand:** `Provider::Codex` adapter, `loop run --continue <run-id>`, and
    `incus` sandbox.
- **Frozen / low-ROI items (not planned unless concrete need arises):**
  - Self-contained `report.html`, dedicated `startup_stall_secs` (superseded by `warn_stall_secs`
    and stop diagnostics), `VERDICT: PASS_WITH_NOTES`, and `--attach`.

### M12 — v2 Pruning & Slim Daemon (Done)
Removed v1 subsystems that added runtime weight and tight coupling to Herdr Desktop:
- Pruned auto-reply supervisor, `llama.cpp` LLM containers, Herdr Desktop JS mod coupling, context
  correlator, external providers, cache store, `daily_tasks`, and `reqwest`.
- Slimmed `tchelvis daemon` to an on-demand Unix socket relay for `orch` and `loop` events with
  idle auto-shutdown (`--idle-secs 300`).
- Introduced `TerminalRuntime` trait over `HerdrClient` and `FakeRuntime` for deterministic testing.

### M13 — Unified Tickets + DAG (Done)
`tchelvis ticket` backed by a unified `tickets` table in `orch.db`:
- Full CLI lifecycle (`list`, `show`, `create`, `update`, `sync`, `delete`, `migrate-legacy`, `lint`).
- Bidirectional Markdown frontmatter sync with canonical `.loops/tickets/<feature>/NN-<slug>.md`
  plus `.tickets/` and legacy `tickets/T-*.md` compatibility.
- Automatic one-time migration from `~/.local/state/tchelvis/daily_tasks.json`.
- Direct integration with `tchelvis loop run --ticket <id>` and `gate_cmds` injection.
- **Reliability additions:** full globs in `files:` for scope/overlap checks, `ticket lint`,
  `_common.md` / `kind: context` shared context injection, `expected_build`, `kind: integration`,
  and the monotonic status guard that prevents a late loop result from regressing a terminal ticket.

### M14 — Interactive Ratatui TUI (Done)
`tchelvis tui`: keyboard- and mouse-friendly terminal dashboard with three top-level tabs:
- **`[1] Board & Runs`:** grouped DAG ticket board (`In Progress`, `Ready / Blocked`, `Backlog`,
  collapsible `Done`, `Runs without ticket`) with one tab per project (repository, plus `General`),
  Markdown briefing/summary pane, ticket creation/status/sync,
  `$EDITOR` integration, loop launch/stop, and on-demand raw log modal.
- **`[2] Workflows & Loops`:** sub-tabs `[1] Workflows` (list, step cards, run/resume/skip/abort/stop),
  `[2] Loops` (stage cards, cycle-aware validator and ASCII flow diagram) and `[3] Blocks`
  (Roles & Gates). `Runs without ticket` lives only in `General`; `[e]` edits in a modal, `Ctrl+G`
  opens `$EDITOR`, `?` lists the key bindings of the screen.
- **`[3] Assistant`:** interactive assistant chat with board context and action approval.
- Built-in theme system (`Default`, `Kanagawa`, `Gruvbox`, `custom` via `theme.toml`), mouse
  `HitMap` toggle, and clipboard copy (`OSC 52` + `wl-copy`/`xclip`).

### M15 — On-Demand LLM Assistant (Phase A and B Done; sessions deferred; compaction/multi-client frozen)
Evolves the old supervisor chat into a lightweight, on-demand assistant (`tchelvis assistant`)
configured under `[assistant]` in `~/.config/tchelvis/config.toml` (`open_ai_compat`, `anthropic`,
`headless_cli`):
- **Phase A (Done):** stateless CLI (`ask`, `summarize`, `plan`, `set-key`, `status`) with optional
  `--apply` and interactive `[3] Assistant` TUI tab with `[A]`/`[D]` approval for proposed
  `orch.db` actions.
- **Phase B (Done):** native SQLite durable history in `orch.db`: one general history capped at
  1000 messages (FIFO), resumed when the TUI opens; the model prompt stays windowed (40 messages /
  24,000 characters). Sessions, a session picker, age-based retention and a 0600 permission check
  are deferred (`t-250541`); background context compaction and multi-client use are frozen.

### M16 — Multiplexer-agnostic terminal runtime (Phases 1–4 Implemented; native `tmux` frozen)
Decouples `orch`, `loops`, `daemon`, `tui`, and `doctor` from Herdr (`hc`) so alternative multiplexers (`tmux`, `zellij`, `Rex`, `Tern`) can be used without regressions ([design](docs/superpowers/specs/2026-12-07-multiplexer-agnostic-runtime-design.md)):
- **Phase 1 — Decouple:** neutral `Pane` + `ProgramStatus` (OSC 7501 shape) and `Multiplexer` trait; remove direct `&HerdrClient` and `hc_bin()` usage across CLI/daemon.
- **Phase 2 — Core services:** `PaneStore` in `orch.db` (labels, parent, lifecycle) and `PollingEventSource` feeding `PaneEvent` into `FleetTracker`.
- **Phase 3 — Generic `command` backend + `tmux` profile:** TOML-driven CLI backend with `tmux` as the stable acceptance profile and unified contract test suite.
- **Phase 4 — `tchelvis exec` shim:** PTY wrapper parsing OSC 7501 status sequences for multiplexers without native status reporting.
- **Phase 5 — Experimental profiles:** experimental TOML profiles (`zellij`, `rex`, `tern`, etc.). A native `tmux` Rust backend (formerly Phase 6) is frozen while the TOML `command` profile meets latency and reliability needs.

---

## Discontinued / Archived in v2

The following v1 milestones were dropped during the TUI-first v2 refactoring (`archive/v1-pre-tui-first`):
- **M0, M1, M1b, M1c, M1d** — `llama.cpp` container validation, local GGUF model picker/fallback/hide-delete, and supervisor decision-quality benchmark (removed with LLM container and auto-reply supervisor pruning).
- **M2, M3, M4** — Herdr Desktop JS mod icon system, compact layout, and Inspector multi-terminal view (superseded by `tchelvis tui` in M14).
- **M7** — Separate Herdr Kanban board mod for `daily_tasks` (superseded by `tchelvis ticket` + `[1] Board & Runs` in M13/M14).
- **M8 (Phase A)** — Container-backed `tchelvis chat ask` + `llm_slot.lock` (superseded by `tchelvis assistant` in M15).
- **M9** — `files-yazi` Herdr Desktop mod (out of scope for TUI-first v2).
- **M10** — User-configurable auto-reply supervisor `[guardrails]` (removed with auto-reply supervisor pruning).

---

## Decisions

| ID | Decision | Date |
| :-- | :-- | :-- |
| D1 | Rename the binary/package from `cockpit` to **`tchelvis`** to avoid the clash with the Cockpit Project. Done in M5a, before the first public release. | 2026-11-14 |
| D2 | **Linux only** for now (`x86_64`, `aarch64`); Homebrew means Linuxbrew. macOS is out of scope. | 2026-11-14 |
| D3 | **No Docker image for the CLI for now.** Users install the `tchelvis` binary natively. Revisit later. | 2026-11-14 |
| D4 | **TUI-first v2 pivot:** prune the auto-reply supervisor, local `llama.cpp` containers, and Herdr Desktop JS mod coupling in favor of a single-binary Ratatui TUI (`tchelvis tui`), unified `orch.db` tickets (`tchelvis ticket`), slim on-demand daemon, and stateless/on-demand LLM assistant (`tchelvis assistant`). | 2026-12-04 |
