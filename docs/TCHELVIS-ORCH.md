# Tchelvis orchestration: a guide for newcomers

This guide explains `tchelvis orch` (coordinator and worker agents),
`tchelvis loop` (sandboxed multi-agent loops), and `tchelvis workflow`
(chained-loop workflows). It assumes you know what a coding agent is, but
nothing about Tchelvis. The reference for every flag is
`tchelvis <command> --help`; this page tells you which command to use and why.

## What it is, and when to use each part

| You want to... | Use | Why |
| :--- | :--- | :--- |
| Hand parts of a task to other agents in their own terminals, and talk to them while they work | `tchelvis orch` | Interactive workers you can inspect, nudge, answer and retry. |
| Run a fixed cycle such as worker, gate, reviewer, critic, in clean headless sessions, with no supervision | `tchelvis loop` | Repeatable loop in a sandbox (`.loops/loops/<name>.toml`); you get one wake-up at the end. |
| Chain multiple loops sequentially into a multi-step run | `tchelvis workflow` | Sequential workflow (`.loops/workflows/<name>.toml`), one active per repository, with pause/resume/skip controls. |

They relate like this: a coordinator agent can launch workers with `orch` and
start loops with `loop`. A loop is not a task of an `orch` run, but its result
arrives in the same mailbox. In both cases the coordinator
**ends its turn** and is woken by `tchelvis daemon`. Nobody polls.

## Pieces

- **Coordinator**: the agent that plans the work. It runs in a multiplexer terminal
  (Herdr by default, or `tmux` / another runtime via `[runtime]` or
  `TCHELVIS_RUNTIME`) and is bound to a **run**.
- **Worker**: a child agent (`claude`, `codex`, `gemini`, `opencode`, `pi`,
  `agy`, or any command) that runs one **dispatch** of one **task**.
- **Run**: one orchestration session, identified by `run_id`. It holds the task
  graph, dispatches and messages.
- **Task**: a node in the run's DAG, with a prompt and optional `--deps`.
- **Dispatch**: one attempt to run a task in a worker terminal. `retry` creates
  a new dispatch; the old one is `superseded`.
- **Mailbox**: messages (`worker_done`, `escalation`, `status`, questions,
  directives) stored in `~/.local/share/tchelvis/orch.db` (SQLite).
- **Daemon**: `tchelvis daemon`. It reads the mailbox and wakes the right
  terminal with a one-line pointer. It makes no LLM decisions.
- **Multiplexer terminals**: each worker, and each loop, lives in a terminal
  pane (Herdr `hc` by default, or `tmux` / another profile via `[runtime]` or
  `TCHELVIS_RUNTIME`). You can attach to any of them to watch.

## Flow

```text
coordinator: launch / dispatch ──► worker runs in its own terminal
coordinator: END TURN (no sleep, no hc read loops)
worker:      worker_done | ask | (blocked or silent)
daemon:      sees the event ──► wakes coordinator: "[tchelvis] You have N message(s)..."
coordinator: orch check --run <id> ──► reads results, replies, or dispatches more
```

Silence is never proof of exit. A worker that goes quiet is handled by the
recovery path described below, not by assuming it finished.

## First use, step by step

1. **Install and set up.** Build or install `tchelvis`, then run
   `tchelvis setup`. The on-demand daemon (`tchelvis daemon`, default idle shutdown 300s) starts by itself when needed. `tchelvis doctor` checks the active runtime (`hc`, `tmux`, etc.) and its capabilities, `orch.db`, the daemon and the
   skill.
2. **Install the skill.** `tchelvis setup` installs `/orchestration-tchelvis`
   for supported agents. Inside your coordinator agent, run
   `/orchestration-tchelvis`, or print the guide with `tchelvis orch skill`.
3. **Run a one-shot launch.** From the coordinator's terminal (Herdr by default, or `tmux` / another configured multiplexer):

   ```bash
   tchelvis orch launch --agent claude --title "Implement JWT" \
     --prompt "Add JWT middleware and run cargo test." --worktree new-child
   ```

   This creates a run bound to your terminal, a task and a worker. Then the
   coordinator ends its turn.
4. **Wait for the wake-up.** The daemon sends a pointer when the worker
   finishes or asks a question. Then run `tchelvis orch check --run <run_id>`.

## `tchelvis orch` commands

Every mutating command accepts `--json`. Most also accept `--request-id <id>`
(an idempotency receipt), except `release`.

| Command | Purpose | Main flags | Example |
| :--- | :--- | :--- | :--- |
| `launch` | Run preflight, create run (optional), task and dispatch in one step | `--agent`, `--prompt`, `--title`, `--run`, `--worktree current\|new-child` | `tchelvis orch launch --agent codex --prompt "Fix the parser"` |
| `run-create` | Create a run bound to the coordinator terminal | `--title`, `--coordinator` | `tchelvis orch run-create --title "Auth refactor"` |
| `task-create` | Add or update a DAG task | `--run`, `--id`, `--title`, `--prompt`, `--deps <csv\|json>` | `tchelvis orch task-create --run r1 --id b --title "Test" --prompt "..." --deps a` |
| `dispatch` | Start a worker for a task, or attach an existing terminal | `--run`, `--task`, `--agent` or `--terminal`, `--worktree` | `tchelvis orch dispatch --run r1 --task a --agent claude --worktree new-child` |
| `check` | Read and acknowledge pending messages for your terminal | `--run`, `--terminal`, `--peek` (read without acknowledging) | `tchelvis orch check --run r1` |
| `status` | Show tasks, dispatches, messages, open questions and unread counts | `--run`, `--json` | `tchelvis orch status --run r1` |
| `reply` | Answer a worker question and wake the worker | `--question-id`, `--body` | `tchelvis orch reply --question-id q1 --body "Use 15m expiry."` |
| `send` (report) | Worker reports to its parent | `--type worker_done\|escalation\|status`, `--outcome succeeded\|failed`, `--dispatch-id`, `--body` | `tchelvis orch send --type worker_done --outcome succeeded --dispatch-id d1 --body "Tests pass"` |
| `send` (directive) | Coordinator sends a message to a running worker | `--to dispatch:<id>`, `--body` | `tchelvis orch send --to dispatch:d1 --body "Also cover refresh."` |
| `ask` | Worker asks a blocking question, then ends its turn | `--dispatch-id`, `--question` | `tchelvis orch ask --dispatch-id d1 --question "15m or 1h?"` |
| `retry` | Supersede an attempt and launch a new one for the same task | `<dispatch_id>` | `tchelvis orch retry d1` |
| `stop` | Close the worker terminal, mark the dispatch stopped, make the task retryable | `<dispatch_id>` | `tchelvis orch stop d1` |
| `release` | Opt-in cleanup of a finished worker terminal and its `new-child` worktree | `--dispatch-id`, `--force` | `tchelvis orch release --dispatch-id d1` |
| `skill` | Print the full Markdown guide for coordinators and workers | none | `tchelvis orch skill` |

### Agent presets

`--agent` takes a preset (`claude`, `claude-code`, `codex`, `gemini`,
`opencode`, `pi`, `agy` or `antigravity`) or a full command, split with POSIX
shell quoting. Put extra flags inside the same string:

```bash
tchelvis orch launch --agent "agy --model 'GPT-OSS 120B (Medium)'" --prompt "..."
```

`agy` and `antigravity` get `-i` added, because agy reads the prompt only
through `-i`. Any other command receives the prompt as its last positional
argument.

## Dependencies, worktrees and release

- **Dependencies.** A task with `--deps a,b` becomes `ready` when those tasks
  complete. Nothing is dispatched automatically: the coordinator dispatches it.
- **Worktrees.** `--worktree current` (the default) runs the worker in the
  current checkout. `--worktree new-child` gives it its own git worktree and
  branch `orch/<run_id>/<task_id>`. Use `new-child` when workers run in
  parallel; merging the branches is up to you.
- **Release.** `release` closes a finished worker's terminal and removes a
  `new-child` worktree. It refuses dirty or unmerged worktrees unless you pass
  `--force`. Even with `--force`, it keeps the `orch/<run_id>/<task_id>`
  branch. Delete that branch yourself when you no longer need it.

## Questions and messages

- A worker asks with `orch ask`, then ends its turn. The coordinator sees the
  question in `orch check` and answers with `orch reply`. The reply wakes the
  worker.
- A coordinator nudges a running worker with `orch send --to dispatch:<id>`.
- Workers never poll. They run `orch check` only when they receive the pointer
  `[tchelvis] You have N orchestration message(s)...`.

## Recovery: `send -> retry -> stop`

Use this order when a worker has not reported:

1. **`send`**: a live worker that needs a nudge or new instruction.
   `tchelvis orch send --to dispatch:<id> --body "..."`
2. **`retry`**: a worker that stopped, failed or stalled. It marks the old
   attempt `superseded` and launches a new one. There is a circuit breaker after
   three failures. Completed or superseded dispatches cannot be retried.
   `tchelvis orch retry <dispatch_id>`
3. **`stop`**: cancel a runaway worker cleanly. The task becomes retryable and
   dirty worktrees are kept. `tchelvis orch stop <dispatch_id>`

Check `tchelvis orch status --run <run_id>` before choosing one.

The daemon also helps with two safety nets. If a worker returns to its prompt
for 1500 ms without `worker_done` or `ask`, the coordinator gets an escalation
with the last 25 sanitized lines. If a worker stays blocked on a prompt for
3000 ms, the coordinator gets an escalation too.

## `tchelvis loop` for coordinators

A coordinator can start a fixed loop (`.loops/loops/<name>.toml`) with one terminal and one wake-up:

```bash
tchelvis loop check worker-reviewer-critic
tchelvis loop run worker-reviewer-critic "Implement and verify X..." --detach
# End your turn. When woken by "[tchelvis] You have N orchestration message(s)...":
tchelvis orch check --run loop_<RUN_ID>
tchelvis loop result <RUN_ID>
```

The end notice waits 30 s before the daemon sends its pointer. Running
`loop status`, `loop result` or `loop report` on a finished run from the
caller terminal acknowledges it, so a coordinator that already read the result
gets no pointer for it. Other terminals reading the result do not acknowledge
anything.

| Command | Purpose |
| :--- | :--- |
| `loop check <loop>` | Validate loop, config, sandbox and model plan. Spends no tokens. `--live` also probes models; `--use stage=cli[:model]` tests overrides; `--interactive` checks that the providers expose the structured protocol. |
| `loop run [loop] [prompt] --detach` | Start the run in a background terminal and print `RUN_ID` (`<loop>` is optional when `--ticket` or `--input-file` defines `workflow:`). `--ticket <id>` binds a ticket from `orch.db` (loading its briefing, `files:`, `expected_build`, shared context and `gate_cmds`); `--gate-cmd <cmd>` injects extra gate commands; `--input-file <path>` reads the task from a file; `--caller <term>` / `TCHELVIS_CALLER` sets who to notify; `--from-head` ignores uncommitted changes; `--from-ref <ref>` starts from a specific branch/commit; `--strict` requires a clean working tree (overrides `dirty_tree_policy`); `--max-cycles <N>` sets the cycle cap; `--use stage=cli[:model]` overrides a model; `--interactive` uses structured long-lived sessions; `--smoke` also runs `integration_only` smoke gates; `--commit-on-pass` commits the loop branch only on `PASS`. Exit codes without `--detach`: `0` PASS, `1` ERROR, `2` usage, `3` ESCALATE, `4` CANCELLED, `5` PAUSED. |
| `loop resume <run_id>` | Create a new immutable run from a non-`PASS` run (`ESCALATE`, `ERROR`, `STALLED`, `PAUSED`, `CANCELLED`), reusing its saved branch and artifacts. Supports `--extra-cycles <N>` / `--max-cycles <M>`, `--from-stage <stage>`, `--use ...`, `--note "..."` / `--note-file <path>`, `--interactive`, `--caller <term>`, and `--detach`. Refuses `PASS` (use `loop run --from-ref <branch>` instead). With `--all-paused` (no run id), revalidates disk, sandbox and provider credentials, clears the verified infrastructure latches and resumes every paused run. |
| `loop list --active` | Show runs still in progress. `--runs` shows all recorded runs; `--all` includes every project and orphan runs whose origin worktree is gone. |
| `loop status [run_id] --json` | Current or final state (`PASS`, `ERROR`, `ESCALATE`, `CANCELLED`, `PAUSED`). |
| `loop inspect [run_id] [--json]` | Detailed diagnostics: reason, `stop_hint`, preserved artifacts, logs, and whether the run is resumable. |
| `loop logs [run_id] [--stage <id>] [--json]` | Sanitized per-stage logs (plain text or structured JSON). |
| `loop result [run_id] [--json \| --yaml]` | The five-line summary or compact structured receipt. |
| `loop report [run_id]` | The full sanitized `report.md`. |
| `loop stats [--since <date>] [--by workflow\|provider\|model] [--json \| --csv]` | Aggregate durable usage, cost, cache hits, stalls and rework from `orch.db` across projects. Filters: `--until`, `--project`, `--campaign`, `--workflow`, `--model`, `--status`, `--failure-kind`; `--by` accepts `workflow`, `provider`, `model`, `failure_kind`, `project` or `campaign`; `--cost-benefit` reports PASS rate, median duration, average cycles and cost per PASS. Legacy `.loops/loop-usage/` reports are imported when present. |
| `loop stop [run_id]` | Cancel an active run. Without an ID, the only active one in the current repository. |
| `loop watch [run_id]` | Follow a running loop live: active stage, detected tool, heartbeat, `model_timeout`/`tool_timeout_cap` budget and the last log lines. Read-only. |
| `loop clean [run_id] --yes [--purge]` | Delete finished run directories and clones. Keeps `loop/*` branches and history; `--purge` also removes the run records from `orch.db`. |

### `loop init`: local vs global

`tchelvis loop init` initializes only `<repo>/.loops/` (the default and `--local`) and warns when `~/.config/tchelvis/loops.toml` is missing. `tchelvis loop init --global` creates or verifies `~/.config/tchelvis/loops.toml` (`0600`, asking before overwriting) and also initializes `<repo>/.loops/` when the current directory is inside a git repository.

### Safety limits

- **The loop never merges or pushes.** Each run works in its own clone and
  commits only to a new local branch `loop/<loop>-<run_id>`. Your checkout
  and `.gitignore` are not touched.
- **`auto_approve_in_sandbox` is for you to set.** `~/.config/tchelvis/loops.toml`
  ships with it `false`, and `loop run` refuses to start until you review the
  sandbox and set it to `true`. An agent must not change this setting for you.
- **Loops with `agy` ask first.** `tchelvis loop run` asks `[y/N]` before
  any stage that can run `agy`, because Google's consumer terms do not support
  wrapping `agy` in third-party tools. It refuses under `--detach`; only the
  user may turn the notice off with `agy_warning = false` in `loops.toml`.
- **`bwrap` shares the network.** `bwrap` is the default sandbox. It makes `/`
  read-only and leaves only the run workspace writable. But network access,
  `localhost` services and abstract sockets stay reachable.
- **`kind = "inherited"` trusts an outer sandbox.** Use it only when `tchelvis`
  already runs inside an isolated container or jail where nested `bwrap` is not
  needed or unavailable.
- **`kind = "none"` runs with no sandbox at all.** Two gates are needed:
  `kind = "none"` plus `allow_unsandboxed = true` in
  `~/.config/tchelvis/loops.toml` (and the usual `auto_approve_in_sandbox`).
  The agent then runs as your user with `HOME`, network, the main repository,
  the `tchelvis` state (`~/.config`, `~/.local/share`, `~/.local/state`) and
  multiplexer terminals in reach; `sudo`, `hc`/`tmux` and container sockets are anybody's.
  Line 1 of `loop result`/`loop status` and the report say `SEM SANDBOX`, and
  the ticket coordinator asks before merging such a run. Logins are the normal
  ones from `HOME` (`agy` gets the session bus, so no separate loop login).
- **Models from the repository need confirmation.** Use
  `tchelvis loop models confirm <loop>` when running with `--detach`.

### Failures, `PAUSED` and infrastructure pauses

A non-`PASS` run records one closed `failure_kind` in `state.json`:
`tool_timeout`, `model_timeout`, `stalled`, `scope_violation`, `gate_failed`,
`review_rejected`, `infra` or `cancelled`. `DISK_LOW` no longer exists as a
status: disk and other environmental trouble ends the run as `PAUSED` (exit
code `5`, the historical `DISK_LOW` code), and legacy `state.json` files still
load. `PAUSED` is not a failed ticket and is never reclaimed by retention.

Auth, quota, disk, sandbox and network errors are classified as infrastructure
and open a scoped pause latch in `orch.db` (`global` or `provider:<name>`). A
new dispatch that matches a latch is refused before creating a workspace, sandbox
or model call; a campaign wave pauses instead of marking tickets failed. After
fixing the environment, run:

```bash
# Revalidates disk, sandbox and provider credentials, clears the verified latches
# and resumes every PAUSED run.
tchelvis loop resume --all-paused
```

Every dispatch performs a disk preflight before starting, using the
configured floor and, for `loop resume --all-paused`, the average disk per run
across all paused candidates.

### Timeouts and structured sessions

- `model_timeout` is the time the model itself may spend on a stage; the older
  `stage_timeout_secs` / `timeout_secs` names remain read aliases.
- `tool_timeout_cap` is the hard ceiling while a tool is open, and
  `tool_extension_slice` is the size of each extension. `tool_timeout_cap` may
  not be lower than `model_timeout`.
- `tool_stall_secs` keeps extending a stage while a tool is active.
- A ticket frontmatter `expected_build` (e.g. `expected_build: 45m`) widens the
  tool ceiling for that ticket's stages and scales `max_duration_secs`
  proportionally, so a real build is not mistaken for a stall.

These keys are accepted in the loop TOML (top level and per stage in
`[stages.<id>]`) and as defaults or per-stage overrides in
`<repo>/.loops/config.toml`. `tchelvis loop watch` shows the active stage's
elapsed time against both budgets.

`--interactive` (on `loop run` and `loop resume`) drives LLM stages as
long-lived structured sessions instead of a one-shot PTY: `stream-json` for
`claude`/`agy`, `rpc` for `pi` and `acp` (JSON-RPC 2.0) for `opencode`. This
allows a proactive remaining-time warning to be injected mid-turn; all
adapters keep the same usage, tool and stop-diagnostic telemetry.

### Smoke gates, scope and shared context

`[[gate.smoke]]` in `~/.config/tchelvis/loops.toml` runs the built artifact for
real and is inherited by every loop:

```toml
[[gate.smoke]]
name = "http-health"
start_cmd = "./target/debug/app --port 0"
health_cmd = "curl -fsS http://127.0.0.1:8080/health"
ready_timeout = "30s"
health_interval = "500ms"
fail_on_stderr = ["panic"]
display = "virtual"      # own Xvfb; never the host display
scope = "integration_only"
```

`cmd = "..."` checks `expect_exit`; `start_cmd` + `health_cmd` starts a service,
probes it until healthy and always tears it down (SIGTERM, then SIGKILL), so no
process or port survives the gate. A missing `Xvfb` is `NOT_RUN` and never a
silent pass; `tchelvis doctor` reports the capability. `scope =
"integration_only"` gates run only with `loop run --smoke` or when the ticket
has `kind: integration`.

Tickets now support:

- full globs in `files:` (`src/**/*.rs`, `docs/*.md`, `[a-z]*`), used for scope
  checks and for parallel overlap detection;
- `tchelvis ticket lint [--feature <name>] [--json]`, which reports scope
  conflicts, dependency cycles, missing workflows and (from history) suggests a
  cheaper loop when a small ticket requests a large one;
- `_common.md` and sibling files with `kind: context`, injected as shared
  feature context into every stage of a `--ticket` run and never indexed as
  tickets;
- a monotonic status guard: a late loop result never regresses a ticket already
  `merged`, `done` or `cancelled`.

### Campaigns: a ticket DAG on `integration/<campaign>`

`tchelvis campaign` runs a feature's ticket DAG in dependency waves, reusing the
same loop engine on a dedicated `integration/<campaign>` worktree:

| Command | Effect |
| :--- | :--- |
| `campaign run <campaign> [--max-parallel N] [--auto-merge] [--from-ref <ref>] [--interactive] [--detach]` | Start the campaign; tickets are grouped by the campaign's feature |
| `campaign status [campaign] [--json]` | Show one campaign or list all campaigns for this repository |
| `campaign pause <campaign>` / `campaign resume <campaign>` | Pause and stop active loops / resume from persisted DAG state |
| `campaign stop <campaign>` | Cancel the campaign and stop active loops |

Defaults live under `[campaign]` in `.loops/config.toml`:

```toml
[campaign]
max_parallel = 3
integration_prefix = "integration/"
auto_resume_tool_timeouts = 1

[campaign.auto_merge]
enabled = true
into = "integration/<campaign>"   # must start with integration_prefix; main/master refused
require = ["gate_green", "review_approved", "scope_ok", "no_conflicts"]
mark_ticket = "merged"             # or "done"
post_merge_gate = ["cargo test"]
clean_workspace_on_merge = true
allow_unsandboxed_auto_merge = false
```

Auto-merge is opt-in and never pushes. `--auto-merge` enables the configured
policy for one run; each `PASS` must satisfy every `require` prerequisite, and a
conflict or out-of-scope diff becomes `needs_decision` instead of a silent
merge. A `tool_timeout` is retried up to `auto_resume_tool_timeouts` times
before the ticket needs a decision. Campaign state and decisions stay in
`orch.db`.

### History, quotas and cleanup

Loop history and usage are durable in `orch.db` (`loop_runs` and
`loop_stage_executions`), so `loop stats` works outside a repository, aggregates
multiple projects and can filter by project or campaign. `loop clean` removes
run directories but keeps this history; `loop clean --purge` removes the
records too.

Retention under `[retention]` in `~/.config/tchelvis/loops.toml` accepts
`on_finish`, `keep_escalated_for`, `keep_last`, `max_age`, `max_total_size`,
`max_project_size` (`max_project_size_bytes` alias), `warn_total_size`,
`min_free_disk` and `clean_on_merge`. All new fields are optional and
backwards-compatible. `<repo>/.loops/config.toml` may override only
`max_project_size` and `clean_on_merge`:

```toml
[retention]
keep_last = 5
max_age = "7d"
max_project_size = "60G"
warn_total_size = "20G"
clean_on_merge = true
```

`loop gc` enforces the quotas and retention limits: for `max_total_size` and
`max_project_size` it removes regenerable caches first and, if still over the
limit, removes full run state directories (oldest finished runs first); it also
enforces `max_age` and `keep_last` on finished runs while protecting active,
`PAUSED`, and `ESCALATE` runs within `keep_escalated_for`. Automatic post-run
GC runs whenever `max_total_size`, `max_project_size`, `keep_last`, or `max_age`
is configured, and `loop gc` alerts when orphan directories exist in
`<state_dir>/loops/` missing from `orch.db`.

`loop prune [--keep-last <N>] [--older-than <dur>] [--include-orphans] [--dry-run]`
removes old finished run state directories under `<state_dir>/loops/` (keeping
logs/metadata in `orch.db` and `.loops/runs/`), always protecting active and
`PAUSED` runs. `--include-orphans` also scans `<state_dir>/loops/` for
directories missing from `orch.db`, using mtime as age and skipping directories
with an active `engine.lock`.

`loop du` reports real usage, reclaimable bytes and age, and both `loop du` and
pre-dispatch quota checks (`check_project_size_quota`) emit non-blocking
warnings when `<state_dir>/loops/` exceeds `warn_total_size` (or 80% of
`max_total_size` when unset) or when free disk drops below `min_free_disk` (or
the 10 GiB default warning threshold). `clean_on_merge` reclaims a `PASS`
workspace as soon as its ticket becomes `merged`/`done`. Orphan runs from a
deleted worktree stay visible in `loop list --runs` as
`[órfã: worktree ausente]` and remain measurable and cleanable. `loop report`
and `loop inspect` also include the chronological timeline and the "Trabalho
refeito" counters (command reruns, cache hit/miss, cold builds, cycle retries,
resume-chain depth).

### Evidence-based routing

A stage can declare a `ladder` instead of a single model:

```toml
[[stages]]
id = "implement"
role = "worker"
ladder = ["claude:sonnet", "agy:gemini", "opencode"]
```

The first entry is the primary model and the rest compile to automatic cycle
escalations (`from_cycle = 2`, `3`, ...); `ladder` is mutually exclusive with
`escalate`. With `[routing] auto_demote = true` (default `false`), a primary
that accumulates `consecutive_failures` (default `3`) non-infrastructure
failures within `window_hours` (default `24`) is demoted to the first model
explicitly approved in its `fallback` list. Infrastructure and cancellation are
ignored, and the change is reported in `state.json`/`report.md`.

## Chained workflows (`tchelvis workflow`)

A **workflow** chains multiple loops sequentially in `.loops/workflows/<name>.toml`. Only one workflow runs at a time per repository, on its own `workflow/<name>-<run_id>` branch, with state in `.loops/workflow-runs/<id>/`:

```bash
tchelvis workflow list
tchelvis workflow run <name> [--background]
tchelvis workflow status <run_id> [--json]
tchelvis workflow resume <run_id> [--prompt "..." | --prompt-file <path>]
tchelvis workflow skip <run_id>
tchelvis workflow abort <run_id>
tchelvis workflow stop <run_id>
```

Repositories created before the 2026-12 layout change (where loops lived in `.loops/workflows/` instead of `.loops/loops/`) will report `old .loops layout detected`; migrate once using [`docs/migrations/2026-12-loops-layout.md`](migrations/2026-12-loops-layout.md).

## From a spec to merged branches

When a feature is too large for a single session or loop, pair `/to-tickets`
with `/orchestration-tchelvis`:

1. **Split the spec with `/to-tickets` and sync to `orch.db`.** Run `/to-tickets` on your spec (file
   path or conversation). It asks about any open decisions, proposes vertical
   slices plus a final `integration` ticket, waits for your approval, and writes
   `.loops/tickets/<feature>/NN-<slug>.md` (or `.tickets/<feature>/` when
   `.loops/` does not exist). Run `tchelvis ticket sync` (or press `r` in `tchelvis tui`) to index them into `orch.db`.
2. **Coordinate with `/orchestration-tchelvis` or `tchelvis tui`.** Follow **Running Tickets with
   Loops**: the coordinator asks once to create `integration/<feature>` in its
   own git worktree, checks `tchelvis loop list` and `tchelvis loop check` from
   inside that worktree, launches independent ready tickets with
   `tchelvis loop run <loop> --ticket <id> --detach` (or `--input-file <path>` / `--gate-cmd <cmd>`, up to
   `max_concurrent`), and ends its turn. You can also inspect the DAG, cycle statuses, launch (`l`) or stop (`x`) loops, and view logs (`o`) interactively in `tchelvis tui`.
3. **Merge and review.** On each wake-up, it checks `tchelvis orch check` and
   `tchelvis loop result`, merges `PASS` branches whose changed files stay
   inside the ticket's `files` via `git -c core.hooksPath=/dev/null -c core.fsmonitor=false merge --no-ff <branch>`, stops
   on out-of-scope edits or failures (where `tchelvis loop inspect` / `tchelvis loop resume` can diagnose or continue non-`PASS` runs), and finishes with an optional independent
   `tchelvis orch launch` review. Merging into `main` is always your call.

Known limits:

- `tchelvis loop` supports `claude`, `agy`, `opencode`, and `pi` stages only (`pi` must be the managed install at `~/.pi/agent`).
- `.loops/runs` inside the integration worktree is removed if you delete that
  worktree.

## Troubleshooting

- **No wake-up arrived.** Run `tchelvis orch check --run <run_id>`. Act on
  any message it shows; delivery is postponed while your terminal is busy or
  blocked. Run `tchelvis doctor`
  to confirm `tchelvis daemon` is running. Check `tchelvis orch status` for
  unread counts (a loop's end notice is counted only after its 30 s wait). A
  pointer can be sent again if it was not read; a late one ends with
  `(oldest message N min old)`. No pointer comes for a loop whose result you
  already read with `loop status|result|report` from the caller terminal. If the
  terminal no longer exists, `tchelvis loop list --runs` shows the run as not
  delivered.
- **A worker stopped without reporting.** Run `tchelvis orch status --run <run_id>`,
  then follow `send -> retry -> stop`. Attach to its terminal (`hc attach` on Herdr,
  or your multiplexer's attach command) to see what it is doing.
- **A loop ended as `PAUSED`.** This is infrastructure, not a failed ticket:
  fix credentials/quota/disk/sandbox and run `tchelvis loop resume --all-paused`.
  `loop inspect` shows the `failure_kind` and the recorded reason.
- **A campaign stopped before finishing the DAG.** `tchelvis campaign status
  <campaign>` shows the decisions; `pause`/`resume` preserve the DAG state in
  `orch.db`. A ticket marked `needs_decision` waits for you, and a paused wave
  resumes without re-running finished tickets.
- **The loop terminal is not shown as a tab.** Loop terminals are background
  terminals named `loop-<RUN_ID>` (managed by Herdr `hc` or your configured
  multiplexer). They have no pane. Check active and
  completed runs in `tchelvis tui` (`[1] Board & Runs`, press `o` for raw logs),
  or run `tchelvis loop status <run_id>` / `tchelvis loop list --runs`.
- **`loop auth login agy` needs a browser.** If the browser does not open,
  attach to the terminal (`hc attach <addr>` on Herdr, or your multiplexer's
  attach command) and copy the URL.

## Related

- Reference: `tchelvis orch --help`, `tchelvis loop --help`, `tchelvis workflow --help`, `tchelvis campaign --help`.
- Terminology: [`GLOSSARY.md`](../GLOSSARY.md) and [`docs/migrations/2026-12-loops-layout.md`](migrations/2026-12-loops-layout.md).
- Design of the loop engine: `docs/superpowers/specs/2026-11-23-loop-engine-design.md`.
- Main README: [`README.md`](../README.md).
