# Tchelvis (TUI-First v2)

A lightweight, TUI-first multi-agent DAG orchestrator, sandboxed loop runner, unified ticket board, and on-demand LLM assistant—designed to run side-by-side with CLI coding agents in [Herdr](https://herdr.dev) (`hc 0.1.20+`, default), `tmux`, or other terminal multiplexers. Ships as a single Rust binary named `tchelvis`.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE-MIT)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE-APACHE)

> **AI agents:** to install, update, or configure `tchelvis`, follow [`docs/agent-install.md`](docs/agent-install.md).
> For coordinator/worker orchestration and loops, see [`docs/TCHELVIS-ORCH.md`](docs/TCHELVIS-ORCH.md).

---

## Install, Setup, Doctor & Uninstall

### Prerequisites

- **Linux** (`x86_64` or `aarch64`)
- **[Herdr](https://herdr.dev)** (`hc` CLI `0.1.20+`, default) **or** `tmux` / another multiplexer via `[runtime]` or `TCHELVIS_RUNTIME` in `PATH` (for `tchelvis orch`, `tchelvis loop --detach`, and `tchelvis label`)
- **Rust toolchain** (`cargo` 1.75+) — only if building from source

### Quick install & update

```bash
# Prebuilt binary (stable channel; installs to ~/.local/bin/tchelvis and runs `tchelvis setup`)
curl -fsSL https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/install.sh | sh

# Prebuilt nightly build (latest from `main`)
curl -fsSL https://raw.githubusercontent.com/fabriciof807/Tchelvis-Supervisor/main/install.sh | sh -s -- --channel nightly

# Update
tchelvis update [--channel stable|nightly] [--check] [--no-setup] [--force]
```

### Build from source

```bash
git clone https://github.com/fabriciof807/Tchelvis-Supervisor.git
cd Tchelvis-Supervisor
cargo build --release
install -m 0755 target/release/tchelvis ~/.local/bin/tchelvis
tchelvis setup
tchelvis doctor
```

### Setup, Doctor & Uninstall

- `tchelvis setup` targets: `shell`, `claude`, `opencode`, `pi`, `skills`, `systemd`, `default-loops` (`--only`, `--skip`, `--dry-run`, `--verify`, `--undo`, `--systemd`, `--default-loops`, `--purge`).
- `tchelvis doctor [--json] [--bundle <path>]` verifies the active multiplexer runtime (backend, profile, `experimental` flag, and native-vs-emulated capabilities matrix), hook hashes, `orch.db`, and installed agent skills.
- `tchelvis label <terminal> [k=v ...]` attaches or inspects `cockpit.*` provenance labels on a pane (natively on Herdr, or persisted in `orch.db` `PaneStore` on other multiplexers).
- `tchelvis logs [--agent <id>] [--provider <name>] [--lines 50]` views redacted structured JSONL logs.
- `tchelvis uninstall [--dry-run] [--force] [--purge]` rolls back managed hooks, shell blocks, and manifest state (`--purge` also removes config/data/state dirs and the `tchelvis` binary).

---

## Overview & Core Pillars

Tchelvis v2 focuses on three local-first pillars backed by a single SQLite WAL store (`~/.local/share/tchelvis/orch.db`) and a slim on-demand relay daemon (`tchelvis daemon`):

1. **Orchestrator & Sandboxed Loops (`tchelvis orch`, `tchelvis loop`)**
   - Event-driven parent-child agent orchestration over Herdr (`hc`, default), `tmux`, or custom multiplexer terminals with zero polling and deterministic wakeups.
   - Declarative multi-agent loops (`worker-reviewer-critic`, `spec-feature`, `planner-worker-tester-critic`, `worker-gate-review`, or custom `.loops/loops/*.toml`) running headless in a `bwrap` (or `inherited` / opt-in `none`) sandbox.
   - Configurable working-tree cleanliness via `dirty_tree_policy` (`ignore_paths` by default, ignoring `.loops`, `.work`, `.tickets`, `AGENTS.md`), per-project overrides in `.loops/config.toml`, `--strict`, and `--from-head`.
   - Deterministic `gate_cmds` injection into loop gate stages via `--ticket <id>` or repeatable `--gate-cmd <cmd>`.
2. **Unified Tickets + DAG in `orch.db` (`tchelvis ticket`)**
   - Full ticket lifecycle (`list`, `show`, `create`, `update`, `sync`, `delete`, `migrate-legacy`) stored in `orch.db`.
   - Canonical `.loops/tickets/<feature>/NN-<slug>.md` (`loop-ticket.md` contract) alongside `.tickets/` and legacy `tickets/T-*.md` compatibility, plus one-time migration from `~/.local/state/tchelvis/daily_tasks.json`.
3. **On-Demand LLM Assistant (`tchelvis assistant`)**
   - Stateless CLI (`ask`, `summarize`, `plan`, `set-key`, `status`) and interactive TUI tab (`[3] Assistant`) with optional `--apply` / `[A]` persistence of proposed `orch.db` actions.
   - Configured under `[assistant]` in `~/.config/tchelvis/config.toml` supporting `open_ai_compat`, `anthropic`, and `headless_cli`.

---

## Interactive Ratatui TUI (`tchelvis tui`)

Launch the terminal dashboard in any repository:

```bash
tchelvis tui
```

### Top Tabs

Switch tabs with `F1`–`F3`, `Alt+1`–`Alt+3`, `[` / `]`, or `1`–`3` (inside `[2] Workflows & Loops`, `1`–`3` switch sub-tabs instead):

- **`[1] Board & Runs`**:
  - Grouped DAG ticket board: `In Progress`, `Ready / Blocked`, `Backlog`, collapsible `Done` (toggle with `d` or `Enter`), plus, only in the `General` tab, `Runs without ticket` for loop runs with no linked ticket.
  - One tab per project (repository) above the list: the current repo first, the others alphabetical, `General` last for tickets without a repo. Switch with `Tab` / `Shift+Tab`, `←` / `→` or a click; header counters stay global. Projects come from `orch.db` plus optional `[[projects]]` entries (`path = "..."`) in `config.toml`. Outside the current repo the board is read-only for `l` / `x` (`read-only outside the current repository`); `n`, `r` and `e` act on the repo of the active tab, and `General` tickets exist only in `orch.db` (`e` answers `no file for General tickets`). Legacy tickets with an empty `repo_root` now sit in `General`: to reassign one, put its `.md` under `.loops/tickets/` of the right repo and press `r` (or run `tchelvis ticket sync`) there.
  - Visual stage/cycle progress, Markdown briefing/summary pane, quick ticket creation (`n`), status selector modal (`s`: pick backlog, ready, needs_decision, done or cancelled; Esc cancels), ticket sync (`r`), edit the ticket in a modal (`e`; `Ctrl+G` opens the file in `$EDITOR`), delete it after confirmation (`D`), launch/stop loop (`l` / `x`), and on-demand raw log modal (`o`).
- **`[2] Workflows & Loops`**:
  - Sub-tabs `[1] Workflows` (list, step cards, run, resume `r`, skip `S`, abort `A`, stop `x`), `[2] Loops` (stage cards with cycle-aware validator and ASCII transition diagram) and `[3] Blocks` (Roles & Gates, rendered Markdown). See the [glossary](GLOSSARY.md) for the terms block, loop and workflow.
- **`[3] Assistant`**:
  - Interactive chat (`i` or `Enter` to type), `Ctrl+G` to compose in `$EDITOR`, `p` to prefill `/plan` for ticket generation, `s` to summarize the ticket selected in `[1] Board & Runs`, `A` to apply / `D` to discard proposed `orch.db` actions, and `c` to clear the conversation. The conversation is saved in `orch.db` (one general history of up to 1000 messages, oldest dropped first) and resumes when the TUI reopens; the most recent pending action is restored only in the same repository, and `c` also deletes the saved history. Only the most recent messages (up to 40 / 24,000 characters) are sent to the model, with a separator marking where older ones stop. Saved text is plain in `orch.db`: do not paste secrets into the chat.

Press `?` on any screen to open a window with the key bindings of the current tab, sub-tab, focus and modal.

### Themes, Mouse & Clipboard

| Shortcut | Action |
| :--- | :--- |
| `T` | Cycle built-in themes (`Default`, `Kanagawa`, `Gruvbox`; or load `custom` from `~/.config/tchelvis/theme.toml`) |
| `M` | Toggle terminal mouse capture ON/OFF (also clickable in the header) |
| `y` | Copy selected item ID/summary to clipboard (`OSC 52` + `wl-copy`/`xclip`) |
| `q` / `Q` | Quit TUI |

---

## Interactive Web UI (`tchelvis web`)

Launch the local React web dashboard in any repository:

```bash
tchelvis web
```

- **Default bind**: `http://127.0.0.1:3000`
- **Auto-open**: Automatically opens the default browser on launch.
- **Embedded assets**: The React UI is embedded directly into the `tchelvis` binary at compile time — no Node.js runtime is required.

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--host <HOST>` | `127.0.0.1` | Bind address for the local HTTP server |
| `--port <PORT>` | `3000` | Port for the local HTTP server |
| `--no-open` | `false` | Do not automatically open the web UI in the default browser |

---

## Pillar 1: Orchestrator & Sandboxed Loops

### Multi-Agent Orchestration (`tchelvis orch`)

Event-driven coordinator/worker orchestration over Herdr (`hc`, default) or another configured multiplexer (`tmux`, etc.), backed by `orch.db` and `tchelvis daemon`. See [`docs/TCHELVIS-ORCH.md`](docs/TCHELVIS-ORCH.md) for the full guide.

| Subcommand | Purpose & Key Flags |
| :--- | :--- |
| `tchelvis orch launch` | One-shot run/task/dispatch launch (`--agent <agent\|cmd> --prompt <str> [--title <str>] [--run <id>] [--worktree current\|new-child]`) |
| `tchelvis orch run-create` | Create a run bound to the coordinator terminal (`[--title <str>] [--coordinator <term>]`) |
| `tchelvis orch task-create` | Add a DAG task (`--run <id> --id <task> --title <str> --prompt <str> [--deps <csv\|json>]`) |
| `tchelvis orch dispatch` | Spawn or attach a worker (`--run <id> --task <task> (--agent ... \| --terminal <term>) [--worktree current\|new-child]`) |
| `tchelvis orch send` | Worker report (`--type <worker_done\|escalation\|status> [--outcome succeeded\|failed] --dispatch-id <id> --body <str>`) or parent directive (`--to dispatch:<id> --body <str>`) |
| `tchelvis orch ask` | Worker asks a blocking question and ends turn (`--dispatch-id <id> --question <str>`) |
| `tchelvis orch reply` | Coordinator answers an open question and wakes worker (`--question-id <id> --body <str>`) |
| `tchelvis orch retry` | Supersede attempt and relaunch (`<dispatch_id>`) |
| `tchelvis orch stop` | Close worker terminal cleanly and restore task to retryable (`<dispatch_id>`) |
| `tchelvis orch check` | Read and acknowledge pending inbox messages (`[--run <id>] [--terminal <term>] [--peek]`) |
| `tchelvis orch status` | Inspect run DAG tasks, dispatches, messages, and open questions (`[--run <id>]`) |
| `tchelvis orch release` | Clean up finished worker terminal and `new-child` worktree (`--dispatch-id <id> [--force]`) |
| `tchelvis orch skill` | Print the `/orchestration-tchelvis` Markdown guide |

### Sandboxed Loops (`tchelvis loop`)

Run repeatable multi-agent loops in isolated clones (`~/.local/state/tchelvis/loops/<run-id>/workspace`), committing only to a local `loop/<name>-<run-id>` branch.

#### Dirty-tree policy & `.loops/config.toml`

By default, `dirty_tree_policy` is `ignore_paths`, which ignores untracked/modified metadata paths (`.loops`, `.work`, `.tickets`, `AGENTS.md`) when starting a loop. You can override this globally in `~/.config/tchelvis/loops.toml` or per-project in `<repo>/.loops/config.toml`:

```toml
# .loops/config.toml
dirty_tree_policy = "ignore_paths"   # "ignore_paths" | "strict" | "from_head"
dirty_tree_ignore = [".loops", ".work", ".tickets", "AGENTS.md"]
```

On the CLI:
- `tchelvis loop run <name> ... --strict` enforces a completely clean working tree (disables `dirty_tree_ignore` and `from_head`).
- `tchelvis loop run <name> ... --from-head` starts from `HEAD` even with uncommitted changes.

#### Ticket binding & `gate_cmds` injection

Link a loop run to a ticket in `orch.db` or inject deterministic verification commands into the loop's `gate` stage:

```bash
tchelvis loop run worker-gate-review --ticket ui/01 --detach
tchelvis loop run worker-gate-review "Implement header" --gate-cmd "cargo test --test header_test" --gate-cmd "cargo clippy --tests"
```

#### Caches graváveis (`home_overlay`) e gate sem rede (`command_network`)

No sandbox `bwrap`, diretórios em `home_ro` (como `.cargo`) ficam somente leitura, impedindo que `cargo` baixe crates novos durante um ticket. Para permitir downloads isolados por execução sem alterar o `$HOME` do host, mova o diretório para `home_overlay` em `~/.config/tchelvis/loops.toml` (e opcionalmente desative a rede nas etapas de comando/gate com `command_network = false`):

```toml
# ~/.config/tchelvis/loops.toml
[sandbox]
kind = "bwrap"

[sandbox.bwrap]
home_ro = [".rustup"]
home_overlay = [".cargo"]
command_network = false
```

Com isso, o worker lê o cache existente do host como camada inferior e grava novos crates apenas no overlay da execução (`~/.local/state/tchelvis/loops/<run-id>/home-overlay`, removido pelo `tchelvis loop clean`). Com `command_network = false`, as etapas `command` (gate) rodam com `--unshare-net` usando o mesmo overlay preenchido pelo worker — então `build.rs` ou testes que tentarem acessar a rede falham no gate. O `~/.cargo` do host nunca é modificado (novos crates são baixados novamente em outra execução até existirem no cache do host).

#### Workflows (`tchelvis workflow`)

A workflow chains loops in steps (`.loops/workflows/<name>.toml`); one workflow runs at a time per repository, on its own `workflow/<name>-<run-id>` branch, with state in `.loops/workflow-runs/<id>/`.

| Command | Effect |
| :--- | :--- |
| `tchelvis workflow list` | Workflow definitions and their latest runs |
| `tchelvis workflow run <name> [--background]` | Start a run and print its run id (`--background` detaches; output goes to `runner.log`) |
| `tchelvis workflow status <run-id> [--json]` | State of a run |
| `tchelvis workflow resume <run-id> [--prompt <text> \| --prompt-file <path>]` | Resume a paused run |
| `tchelvis workflow skip <run-id>` / `abort <run-id>` / `stop <run-id>` | Skip the current step / abort / stop the active loop |

#### `.loops/` layout

Loops live in `.loops/loops/*.toml`, workflows in `.loops/workflows/*.toml` and workflow runs in `.loops/workflow-runs/<id>/`. Repositories created before 2026-12 (loops in `.loops/workflows/`, pipelines in `.loops/pipelines/`) must be migrated once: see [`docs/migrations/2026-12-loops-layout.md`](docs/migrations/2026-12-loops-layout.md).

#### Loop subcommands

| Subcommand | Purpose & Key Flags |
| :--- | :--- |
| `tchelvis loop init [--local]` | Initialize `<repo>/.loops/` idempotently (requires a git repo; `--local` is the default) |
| `tchelvis loop init --global` | Initialize `~/.config/tchelvis/loops.toml` (`0600`) and `<repo>/.loops/` when inside a git repo |
| `tchelvis loop new <name> --stages <csv>` | Create `.loops/loops/<name>.toml` and missing custom role `.md` files |
| `tchelvis loop list [--runs \| --active]` | List loops, recorded runs (`--runs`), or active runs (`--active`) |
| `tchelvis loop check <name> [--live] [--use ...]` | Validate the loop, config, sandbox, and model plan (`--live` probes models) |
| `tchelvis loop models <name>` | Show resolved CLI/model per stage (`models set`, `models confirm`) |
| `tchelvis loop auth` / `auth login <cli>` | Run sandboxed CLI auth checks or open login in a multiplexer terminal |
| `tchelvis loop run <name> [prompt \| --input-file <path>]` | Run preflight and stages (`[--ticket <id>] [--gate-cmd <cmd>] [--strict \| --from-head] [--max-cycles N] [--use ...] [--detach] [--verbose]`) |
| `tchelvis loop status [run_id] [--json]` | Inspect current or final run state (`PASS`/`ERROR`/`ESCALATE`/`CANCELLED`) |
| `tchelvis loop result [run_id] [--json \| --yaml]` | Print compact 5-line summary or structured receipt |
| `tchelvis loop stats [--since <date>] [--by workflow\|provider\|model]` | Aggregate usage, cost, cache hits, and stalls from `.loops/loop-usage/` |
| `tchelvis loop logs [run_id] [--stage <id>]` | Print sanitized per-stage logs |
| `tchelvis loop report [run_id]` | Print sanitized `report.md` |
| `tchelvis loop stop [run_id]` | Cancel an active loop via `SIGINT` |
| `tchelvis loop clean [run_id] [--yes]` | Remove finished run directories while keeping `loop/*` branches |

---

## Pillar 2: Unified Tickets + DAG (`tchelvis ticket`)

Tickets live in `~/.local/share/tchelvis/orch.db` and stay synchronized with Markdown files in the repository:

- **Canonical path**: `.loops/tickets/<feature>/NN-<slug>.md` (`loop-ticket.md` contract)
- **Also scanned by `sync`**: `.tickets/` and legacy `tickets/T-*.md`
- **Legacy migration**: `tchelvis ticket migrate-legacy` imports `~/.local/state/tchelvis/daily_tasks.json` into `orch.db` once (also triggered automatically on `tchelvis ticket list`).

| Subcommand | Purpose & Key Flags |
| :--- | :--- |
| `tchelvis ticket list` | List tickets in `orch.db` (`[--feature <name>] [--status <state>] [--all-repos] [--json]`) |
| `tchelvis ticket show <id>` | Show ticket details (`[--json]`) |
| `tchelvis ticket create` | Create a ticket (`--title <str> [--id <id>] [--feature <name>] [--status <state>] [--blocked-by <id>] [--file <path>] [--workflow <name>] [--gate-cmd <cmd>] [--body <md>] [--priority <str>] [--materialize] [--json]`) |
| `tchelvis ticket update <id>` | Update fields (`[--title] [--status] [--blocked-by] [--workflow] [--summary] [--run-id] [--write-frontmatter] [--json]`) |
| `tchelvis ticket sync` | Scan `.loops/tickets/`, `.tickets/`, and `tickets/T-*.md` into `orch.db` (`[--repo <path>] [--json]`) |
| `tchelvis ticket delete <id>` | Delete a ticket from `orch.db` |
| `tchelvis ticket migrate-legacy` | One-time migration from `daily_tasks.json` into `orch.db` (`[--json]`) |

---

## Pillar 3: On-Demand LLM Assistant (`tchelvis assistant`)

Query your board, summarize tickets, or break goals into DAG tickets on demand:

```bash
tchelvis assistant status
tchelvis assistant set-key                                   # reads key from stdin -> ~/.config/tchelvis/assistant_api_key (0600)
tchelvis assistant ask "What is blocked right now?" --ticket ui/01
tchelvis assistant plan "Add OAuth login" --apply
tchelvis assistant summarize ui/01 --apply
```

Configure `[assistant]` in `~/.config/tchelvis/config.toml` (plaintext `token`, `api_key`, `password`, or `secret` keys in `config.toml` are rejected):

```toml
schema_version = 1
theme = "kanagawa" # optional: "default" | "kanagawa" | "gruvbox" | "custom"

[assistant]
provider = "open_ai_compat"          # "open_ai_compat" | "anthropic" | "headless_cli"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder:7b"
# cli_command = "claude -p"          # used when provider = "headless_cli"
timeout_secs = 90
```

---

## Slim On-Demand Relay Daemon (`tchelvis daemon`)

`tchelvis daemon` is a single-instance Unix domain socket relay for `orch` and `loop` events. It starts automatically on demand and exits after idle timeout:

```bash
tchelvis daemon                      # default --idle-secs 300
tchelvis daemon --idle-secs 0        # disable idle auto-shutdown
```

---

## Multiplexer-Agnostic Runtime (`[runtime]` & `tchelvis exec`)

`tchelvis` defaults to Herdr (`hc`) and also supports `tmux` (stable) and other multiplexers through the generic TOML-driven `command` backend.

### Selection Precedence

1. `TCHELVIS_RUNTIME` environment variable: `herdr` or `command:<profile>` (shorthands `tmux`, `zellij`, `rex`, `tern` are also accepted).
2. `[runtime]` in `~/.config/tchelvis/config.toml`:
   ```toml
   [runtime]
   backend = "command"          # "herdr" | "command"
   profile = "tmux"             # built-in profile name or custom ~/.config/tchelvis/runtimes/<name>.toml
   poll_interval_ms = 1000      # polling interval when backend has no native event stream
   status_shim = "auto"         # "auto" | "always" | "never"
   ```
3. Autodetection: probes `hc` (`herdr`) first, then `$TMUX` (`command:tmux`), then `$ZELLIJ` (`command:zellij`).

### Built-in & Custom Profiles

- **Stable**: `herdr` (default) and `tmux` (`command:tmux`).
- **Experimental (unverified)**: `zellij`, `rex`, and `tern` built-in TOML profiles (`experimental = true`; unverified against official binaries/docs).
- **Custom / overrides**: place a TOML profile at `~/.config/tchelvis/runtimes/<name>.toml` to add a new multiplexer or override a built-in profile without recompiling.

### Status Shim (`tchelvis exec -- <cmd>`)

For multiplexers without native status reporting, `tchelvis exec -- <cmd>` wraps the child command in a PTY shim that parses incremental **OSC 7501** status sequences (`idle`, `working`, `blocked`, `done`, `error`), records them in `orch.db` (`PaneStore`), and re-emits the sequences to the outer terminal. With `status_shim = "auto"` (default), `tchelvis` enables the shim automatically whenever the active backend lacks `native_status`.

---

## License

Dual-licensed under either:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
