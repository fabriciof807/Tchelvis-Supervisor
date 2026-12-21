# Decisions

## 2026-12-10 - Per-run `bwrap` `home_overlay` and `command_network` instead of host-side prefetch

- **Decision:** add `[sandbox.bwrap] home_overlay = [...]` (per-run overlayfs upper/work under `~/.local/state/tchelvis/loops/<run-id>/home-overlay`, never mutating the host `$HOME` cache) and opt-in `command_network = false` (passing `--unshare-net` only to deterministic `command` stages) instead of adding a host-side dependency prefetch step and a `tchelvis fetch` sandbox-to-host IPC command.
- **Rationale:**
  - The `bwrap` sandbox already shares the network namespace because agent CLIs require network access; the real blocker for adding crates inside a loop was mounting `~/.cargo` read-only via `home_ro`.
  - Running package-manager commands (`cargo`, `npm`, etc.) directly on the host over a worker-controlled workspace risks host code execution via repository config files such as `rust-toolchain.toml` (`path`), `.cargo/config.toml` (`build.rustc`, credential providers), or `.npmrc`.
  - Mounting the host cache as an overlayfs lower layer with a per-run writable upper layer lets the worker resolve and download dependencies inside the sandbox, lets the gate compile offline when `command_network = false` is enabled, keeps the host cache untouched, and requires no sandbox-to-host IPC surface.

## 2026-12-07 - Multiplexer-agnostic terminal runtime

- **Decision:** decouple the core from Herdr so `orch`, `loops`, `daemon`, `tui`, and `doctor` depend only on 5 universal multiplexer primitives (`list`, `read_tail`, `send_text`, `spawn`, `close`), plus `probe`.
- **Decision:** move labels, parent-child tracking, event streaming, guarded send, and agent status detection into tchelvis services (`orch.db` `PaneStore`, `PollingEventSource` diffing snapshots, and a `tchelvis exec` PTY shim parsing OSC 7501).
- **Decision:** adopt the OSC 7501 (Program Status Protocol) shape (`ProgramStatus`) as the neutral status model.
- **Decision:** ship two Rust backends — `herdr` (default, native) and a generic `command` backend driven by TOML profiles. `tmux` ships as a stable `command` profile (a native `tmux` backend is deferred until measured need); `Rex`, `Tern`, and `zellij` are experimental TOML profiles only, with no tool-specific Rust code while Rex and Tern remain in beta.
- **Rationale:** lets users choose alternative multiplexers without recompiling, absorbs Rex/Tern beta churn in declarative config, and leverages `tmux`'s stable CLI as the acceptance bar for the generic backend. Spec: `docs/superpowers/specs/2026-12-07-multiplexer-agnostic-runtime-design.md`.

## 2026-12-05 - TUI UX mockup adaptation and the Workflow's return

- **Decision (reverts "Terminology: block, loop, workflow, pipeline"):** the `[2] Workflows & Loops` tab is back (the label `[2] Loops` is reverted) with three sub-tabs, `[1] Workflows`, `[2] Loops` and `[3] Blocks` (keys `1`/`2`/`3` inside the tab; the "`3` ignored" rule is reverted).
- **Decision:** a **Workflow** is the old Pipeline under a new name: the same definition, validation and `PipelineRunner`, now with a real executor and the `tchelvis workflow` subcommand (`list`, `run`, `status`, `resume`, `skip`, `abort`, `stop`). "Pipeline" is only kept as a note in the glossary and in the migration doc.
- **Decision (reverts "Board project tabs (one per repository) and General", in part):** project tabs stay, and the current project's tab is the active one on open. `Runs without ticket` leaves each project and exists only in the `General` tab, below the general tickets.
- **Decision:** all UI text is in English.
- **Decision:** `[e]` opens an edit modal for the ticket; `Ctrl+G` opens `$EDITOR` (the old `[e]` behaviour), as in the Assistant. `D` deletes a ticket after confirmation.
- **Decision:** status icons are `● ○ ! ✓ ✗ ◌ –`; no emojis (the M2 rule), so the proposal's `⏳` became `◌` and `⚠` became `▲`.
- **Decision:** the Loops sub-tab shows one card per stage plus the diagram; `Enter` on a card edits that stage's fields.
- **Decision:** new on-disk layout: loops in `.loops/loops/*.toml`, workflows in `.loops/workflows/*.toml`, workflow runs in `.loops/workflow-runs/<id>/`. Existing repositories are migrated once by a standalone script (not a product feature); there is no read fallback, and the TUI and `tchelvis workflow run` warn `old .loops layout detected`. See `docs/migrations/2026-12-loops-layout.md`.
- **Decision (adjusts "Fixed two-line ticket header"):** the header stays two lines; line 2 is `Loop: <name>` (plus `Priority` when not `normal`).
- **Decision:** `?` opens a window listing the key bindings of the current screen (tab, sub-tab, focus and modal).
- **Rationale:** the mockups make the TUI easier to scan, and chained loops were useful enough to bring back under a name that no longer clashes with the loop. Older entries below are kept as history. Spec: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md`.

## 2026-12-05 - Manual ticket status targets in the board

- **Decision:** the board status selector (`s`) offers only `backlog`, `ready`, `needs_decision`, `done` and `cancelled`. `running` and `merged` belong to the loop and `failed` is an execution result, so none of them is a manual target (to reopen a failed ticket, pick `ready` or `backlog`).
- **Decision:** "blocked" is only a label for `needs_decision` (shown as `needs_decision (blocked)`); no new status exists.
- **Decision:** a loop is "active" for a ticket only when `loop_runs` holds a run with the ticket's `active_loop_run_id` and status `RUNNING`. `active_loop_run_id` alone is never cleared, so it cannot prove a live loop.
- **Rationale:** avoids DB/loop divergence and accidental `done`/`running` marks, while letting a ticket stuck in `running` after a dead loop be corrected.

## 2026-12-05 - Fixed two-line ticket header in the board detail pane

- **Decision:** the ticket detail header is always two lines (`<id> <title>`, then the workflow), each truncated with `…` to the pane width by a pure function (`ticket_header_lines`). Status is not shown there because the left list already groups by status.
- **Rationale:** wrapping gave an unpredictable header height that ate content space; truncation is deterministic and testable, and the full title stays visible in the list. Width is counted in `char`s, so wide CJK/emoji may overflow slightly (same limitation as `truncate_chars`).

## 2026-12-05 - Terminology: block, loop, workflow, pipeline

- **Decision:** block = a role or a gate; loop = a cycle of blocks; workflow = loops chained with roles between them (not implemented yet); pipeline = in development and hidden from the TUI. Defined in `GLOSSARY.md`. The TUI tab `[2]` is `Loops` with sub-tabs `Loops` and `Blocks` (keys `1`/`2`, `3` ignored); the `Pipelines` sub-tab and its keys/mouse/cancel handling were removed, while pipeline parsing and validation stay.
- **Decision:** only labels change now. `.loops/workflows/`, `tchelvis loop run <name>` and the ticket field `workflow:` are not renamed; the docs say the field picks the loop to run. A future `loop:` field would keep `workflow:` as a read alias (ROADMAP, M11).
- **Rationale:** renaming persisted names and subcommands would break existing repositories and configs; one meaning per word in the UI, CLI help and docs removes the confusion at no migration cost.

## 2026-12-05 - Board project tabs (one per repository) and General

- **Decision:** a "project" is a repository. The board has one tab per project and a final `General` tab for tickets with an empty `repo_root` (and runs whose directory is not `<repo>/.loops/runs/<id>`). This is distinct from the `general` feature folder `.loops/tickets/general/`, whose tickets have a `repo_root` and stay in their repo's tab. `Runs Avulsos` is gone: runs without a linked ticket are the per-project group `Runs without ticket` (latest 10 per project).
- **Decision:** projects are discovered from `orch.db` (distinct ticket `repo_root` plus the repo derived from each run `dir`) with optional `[[projects]] path = "..."` in `config.toml` (no schema change). Tab order: current repo, the others alphabetical, `General` last. Header counters are global. Worktrees get their own tab (accepted).
- **Decision:** first delivery is read-only for loops outside the current repo: `l` / `x` only act on the current repo (`read-only outside the current repository`). `n` and `r` act on the repo of the active tab; in `General`, `n` creates the ticket only in `orch.db` and `r` only reloads. `e` uses the ticket's own `repo_root` (never the current repo) and answers `no file for General tickets` when there is none; `s` and `a` work in any tab.
- **Decision:** legacy tickets (`repo_root` empty), previously visible and launchable in the current repo, move to `General` and become read-only for `l` / `x`. To reassign one, put its `.md` under `.loops/tickets/` of the right repo and run `r` / `tchelvis ticket sync` there (`ticket update` does not change `repo_root`).
- **Rationale:** separates work of different repositories without a schema change; launching loops in another repo involves sandbox and worktree and deserves its own spec.

## 2026-12-05 - Durable assistant chat history in `orch.db`

- **Decision:** the `[3] Assistente` history lives in the `assistant_messages` table of `orch.db` (SQLite), not in a JSONL file, Pi Durable, Node or Bun. It is one general history capped at 1000 messages: the `INSERT` and the `DELETE` of the oldest rows run in one transaction (FIFO).
- **Decision:** everything that enters `self.messages` in the TUI is persisted (chat, `/plan`, summarize, the "Applied to orch.db" note); `tchelvis assistant ask` stays stateless. `repo_root` is stored as metadata only (no read scope); it just decides whether the most recent pending action is restored (same repository only). A newer reply with actions marks earlier `pending` rows `discarded`, and `c` deletes the saved history too.
- **Decision:** a load failure (corrupt DB, unknown role) shows an error, starts a fresh conversation and disables persistence for that run; a write failure only shows a warning. The model prompt is windowed separately (40 messages / 24,000 characters).
- **Rationale:** transactions, FIFO and outcome `UPDATE` are native in SQL and follow the `tickets` pattern with no new dependency or format. Chat text is plain in `orch.db` (secrets pasted into the chat are stored); the 0600 permission check, sessions, the `H` picker and age retention are deferred to t-250541.

## 2026-12-15 — Modular Loop Efficiency Extensions (`LOOP_STATE_SCHEMA_VERSION = 1`)
- **Decision:** Deliver `diff_only` L1 reviewers, transactional sandboxed `autofix`, lazy conditional `critic` (`on_escalate` / `[stages.when]` / `[critic].sensitive_paths`), and non-destructive `warn_stall_secs` warnings as backwards-compatible additive fields (`#[serde(default)]`) without bumping `LOOP_STATE_SCHEMA_VERSION`.
- **Rationale:** Cuts reviewer token spend, eliminates formatting retries and unnecessary L2 critic runs, and prevents silent-stall blind spots without breaking existing workflows, persisted `state.json` runs, or `orch.db` schema.

## 2026-12-21 — Dogfooding worktrees, canonical `loop:` key, TUI `[l]` error capture, and roadmap pruning
- **Decision:** Resolve `.loops/` definitions and configs in layers (`<worktree>/.loops/` → `<main_repo>/.loops/` via `--git-common-dir`, symlink-safe) while keeping execution state (`runs/`, `workflow-runs/`, `loop-usage/`) and all writes strictly local to the active worktree; emit `loop:` in newly created tickets and expose `--loop` (with `--workflow` alias) while preserving `workflow:` in-place on legacy tickets; delegate Board `[l]` to `Spawner` with `"worker-reviewer"` default and non-blocking `stderr` capture; freeze low-ROI roadmap items (`report.html`, dedicated `startup_stall_secs`, M15 compaction/multi-client, M16 native Rust `tmux` backend) and focus next work on `loop-guardrails`.
- **Rationale:** Eliminates daily friction when running `tchelvis` across linked worktrees without introducing symlink/concurrency hazards in `runs/`, keeps Ratatui rendering non-blocking while surfacing immediate launch errors, and keeps the roadmap aligned with `v0.5.0` reality. Spec: `docs/superpowers/specs/2026-12-19-dogfood-worktrees-design.md`.

## 2026-12-21 — Loop guardrails (`NO_PROGRESS`, consumption budgets, and opt-in `cycle.diff`)
- **Decision:** Add `FailureKind::{NoProgress, BudgetExceeded}` (`RunStatus::Escalate`, exit code `3`) as additive fields (`LOOP_STATE_SCHEMA_VERSION = 1`), short-circuit editing stages on post-retry no-op or tree oscillation via `rejected_trees` (persisted in `state.json` and carried through `FrozenRunConfig` on `loop resume`), enforce `max_turns` / `max_tokens` (`input + output`) / `max_cost_usd` pre-stage, mid-turn in `--interactive`, and post-stage (never penalizing models in `auto_demote` for `BudgetExceeded`, warning in `loop check` when `max_cost_usd` covers `Provider::Agy`), and expose incremental `cycle.diff` strictly as an opt-in read for tool-enabled (`diff_only = false`) stages.
- **Rationale:** Stops wasted cycles and model escalations when workers stagnate or oscillate, bounds runaway interactive turns/spend without coupling to provider pricing tables, and preserves the `2026-12-15` full-diff safety invariant for tool-less `diff_only` reviewers. Spec: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md`.
