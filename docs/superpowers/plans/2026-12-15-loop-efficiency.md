# Loop Efficiency, Diff-Only Reviewer, Deterministic Autofix, Lazy Critic & Silent-Stall Warnings Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cut reviewer token consumption, eliminate trivial formatting retries and redundant checks, make `critic` conditional (L2), emit non-destructive silent-stall warnings without waking the orchestrator on healthy runs, and remove redundant I/O and preflight overhead.

**Architecture:** Five orthogonal, backwards-compatible extensions delivered in four independent waves inside the existing Rust loop engine (`src/loops/`), `orch.db` store (`src/orch/store.rs`), and embedded presets (`assets/loops/`). Every new persisted/TOML field uses `#[serde(default)]`, keeping `LOOP_STATE_SCHEMA_VERSION = 1` and existing workflows/runs intact.

**Tech Stack:** Rust (`cargo test`), Bubblewrap (`bwrap`), Git plumbing (`git diff --numstat/--stat/-U8`), SQLite (`rusqlite` in `src/orch/store.rs`), Serde/TOML, provider CLIs (`claude`, `pi`, `agy`, `opencode`).

**Spec:** [docs/superpowers/specs/2026-12-15-loop-efficiency-design.md](file:///home/ubuntu/projetos/tchelvis-supervisor/docs/superpowers/specs/2026-12-15-loop-efficiency-design.md)

## Global Constraints

- `LOOP_STATE_SCHEMA_VERSION` stays `1`; all new fields on `Workflow`, `Stage`, `RunState`, `RunStateRaw`, `Execution`, `FrozenRunConfig`, and `RawProjectLoopsConfig` use `#[serde(default)]`.
- Every new TOML key must be registered in `WORKFLOW_KEYS` / `STAGE_KEYS` (`src/loops/workflow.rs`), `UnresolvedWorkflow` / `UnresolvedStage`, both branches of `models::resolve_workflow` (`src/loops/models.rs` — do not repeat the zeroing bug at L581–583), `RunStateRaw -> RunState` (`src/loops/state.rs`), and `RawProjectLoopsConfig` (`src/loops/config.rs`, `#[serde(deny_unknown_fields)]`).
- Never execute repo formatters or `.loops/autofix.sh` on the host; all `autofix` runs inside the sandbox via `wrap_for_command` (`--unshare-net` when `command_network = false`, zero LLM credentials).
- Never mount `--ro-bind` on `command` (`gate`) stage workspaces (`pytest`/`cargo`/`jest` write gitignored caches inside the workspace).
- Never skip the initial `workspace.snapshot()` at run start.
- Reuse existing helpers: `pattern_matches_path`, `prepare_exchange`, `is_noisy_diff_path`, `run_bounded_git_diff`, `render_passed_gates_section`, `floor_char_boundary`, `sanitize_multiline`, `parse_cycle_artifact`, `TomlDuration::to_secs_allow_zero`, `collect_tree_cpu_sample`.
- All builds and tests run inside the isolated sandbox (`cargo test`).

## Review Focus

1. **Cross-provider fallback `claude -> agy` on a 120 KiB diff in `diff_only`:** re-render prompt per candidate transport (`80 KiB` total cap for `agy`, `200 KiB` for `stdin` providers) so falling back to `agy` never crashes with `MAX_AGY_PROMPT_BYTES` (pinned in Task 5).
2. **Worker modifies `.loops/autofix.sh` or creates symlinks/deleted paths before `gate`:** filter `changed_files` to existing regular non-symlink files, refuse worker-modified `.loops/autofix.sh`, and roll back out-of-scope autofix edits without raising `SCOPE_VIOLATION` (pinned in Task 7).
3. **`loop resume` after `critic` emitted `RETRY` or `review` emitted `ESCALATE` in the parent run:** propagate `sticky_stages` and `force_start_stage` through `FrozenRunConfig`/`Engine::with_resume` and advance `"ESCALATE"` to `on_escalate` in `compute_resume_point` so `critic` is never skipped and `ESCALATE` never becomes `PASS` (pinned in Task 10).
4. **Wall-clock jump (sleep/suspend) and stage recovery before daemon delivers `msg_loop_warn_*`:** track unchanged `heartbeat_at_ms` with daemon monotonic time (keeping `live_engine_with_old_heartbeat_is_not_killed` passing) and auto-ack pending warnings on recovery/final/CLI inspection (pinned in Task 12).
5. **Legacy workflow with `stall_secs <= 300` (omitting `warn_stall_secs`) and `campaign --auto-merge` when `review` escalates and `critic` approves:** inherited `warn_stall_secs` clamps to `0` when omitted, and `campaign_cli.rs` treats final `critic` `PASS` as `review_approved = true` (pinned in Tasks 10 & 11).

---

## File Structure Overview

- **Wave 1 (Infra + Reviewer L1):**
  - `src/loops/workspace.rs` — `DiffStats`, `Workspace::{diff_with_context, diff_stat_all, diff_numstat}`
  - `src/loops/verdict.rs`, `src/loops/state.rs` — `Confidence`, `parse_confidence`, `summary_line` skip, `Execution.confidence`
  - `src/loops/adapters.rs` — `CommandOptions`, `AdapterResult.response_text`, 4-provider capture, `build_diff_only_prompt`
  - `src/loops/sandbox.rs`, `src/loops/process.rs`, `src/loops/engine.rs` — lazy `WorkspaceSampler`, `TreeDiffCache`, empty `--ro-bind` dir for tool-less `diff_only`, 1x tool fallback
  - `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/preflight.rs`, `src/loops/cli.rs` — `Stage.diff_only`, `SplitProbeTargets.deferred`, `start_cycle` awareness
  - `assets/loops/roles/reviewer.md`, `assets/loops/workflows/*.toml`
- **Wave 2 (Autofix + Fast-Gate):**
  - `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/engine.rs`, `src/loops/adapters.rs`, `src/loops/cli.rs`
  - `assets/loops/roles/worker.md`, `assets/loops/workflows/*.toml`
- **Wave 3 (Lazy Critic):**
  - `src/loops/workflow.rs`, `src/loops/config.rs`, `src/loops/models.rs`, `src/loops/preflight.rs`, `src/loops/engine.rs`, `src/loops/routing.rs`, `src/loops/state.rs`, `src/loops/cli.rs`, `src/loops/campaign_cli.rs`, `src/loops/report.rs`
  - `assets/loops/workflows/worker-reviewer-critic.toml`
- **Wave 4 (Healthy Silence + Non-Destructive Stall Warning):**
  - `src/loops/config.rs`, `src/loops/workflow.rs`, `src/loops/models.rs`, `src/loops/process.rs`, `src/loops/engine.rs`, `src/loops/live_watch.rs`, `src/loops/watch.rs`, `src/loops/cli.rs`, `src/orch/store.rs`

---

## Wave 1 — Infra + Reviewer L1

### Task 1: Workspace Diff Extensions (`-U8`, Full `--stat`, `--numstat`) & `TreeDiffCache`

**Files:**
- Modify: `src/loops/workspace.rs:10-22`, `src/loops/workspace.rs:1223-1345`
- Modify: `src/loops/engine.rs:2407-2435`, `src/loops/engine.rs:3302-3335`, `src/loops/engine.rs:3860-3935`, `src/loops/engine.rs:4083-4138`

**Interfaces:**
- Consumes: `is_noisy_diff_path`, `run_bounded_git_diff`, `MAX_DIFF_BYTES` (`src/loops/workspace.rs`).
- Produces:
  - `pub struct DiffStats { pub added_lines: usize, pub deleted_lines: usize, pub non_noisy_files: usize, pub touched_paths: Vec<String> }` (`src/loops/workspace.rs`).
  - Defaulted `Workspace` trait methods:
    - `fn diff_with_context(&self, tree: &str, context_lines: u32) -> Result<String>` (default delegates to `self.diff(tree)`).
    - `fn diff_stat_all(&self, tree: &str) -> Result<String>` (default `Ok(String::new())`).
    - `fn diff_numstat(&self, tree: &str) -> Result<DiffStats>` (default derives from `changed_files` with 0 lines).
  - Internal `TreeDiffCache` in `Engine::run` keyed by single current `tree: String`, invalidated whenever `current_tree` changes.

- [ ] **Step 1: Write failing tests in `src/loops/workspace.rs` and `src/loops/engine.rs`**

```rust
// workspace.rs tests:
#[test]
fn diff_with_context_uses_requested_context_lines_and_summarizes_noisy_files() {
    // 20-line file edited at line 10 + Cargo.lock edited:
    // diff_with_context(tree, 8) includes lines 2..18 context and summarizes Cargo.lock via --stat.
}

#[test]
fn diff_stat_all_and_diff_numstat_exclude_noisy_and_binary_and_keep_both_rename_sides() {
    // Edit normal file (+3/-1), rename sensitive/a.rs -> other/b.rs, edit Cargo.lock (+500/-0), add binary blob:
    // stats.added_lines == 3, stats.deleted_lines == 1, stats.non_noisy_files == 2 (or exact count),
    // stats.touched_paths contains both "sensitive/a.rs" and "other/b.rs"; diff_stat_all is non-empty.
}

// engine.rs tests:
#[test]
fn tree_diff_cache_reuses_changed_files_and_diff_for_same_tree_and_invalidates_on_edit() {
    // CountingWorkspace wrapper asserts changed_files() and diff() are each called once per unchanged tree
    // across review + end-of-run, and re-invoked after an edit changes tree hash.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::workspace::tests::diff_with_context loops::workspace::tests::diff_stat_all loops::engine::tests::tree_diff_cache`
Expected: FAIL (missing struct/methods).

- [ ] **Step 3: Implement `DiffStats` and `Workspace` trait methods in `src/loops/workspace.rs`**

Add `DiffStats` and defaulted methods on `Workspace`. In `GitWorkspace`:
- Factor `diff_inner(&self, tree: &str, context_lines: Option<u32>)` passing `-U{n}` when `Some(n)` and preserving `is_noisy_diff_path` splitting.
- Implement `diff_stat_all` with `git diff --stat --no-ext-diff --no-textconv --submodule=short <base_tree> <tree>` bounded by `MAX_DIFF_BYTES`.
- Implement `diff_numstat` using `git diff --numstat -z --no-renames --no-ext-diff --no-textconv --submodule=short <base_tree> <tree>`: collect every path into `touched_paths` (`--no-renames` naturally emits both old deleted and new added paths), skip `is_noisy_diff_path` and binary `"-"` entries when summing `added_lines`, `deleted_lines`, and `non_noisy_files`.

- [ ] **Step 4: Wire single-entry `TreeDiffCache` in `Engine::run` (`src/loops/engine.rs`)**

Store `tree_cache: Option<TreeDiffCache>` keyed by `tree: String`, holding lazy `changed_files`, `diff_stat_all`, `diff_numstat`, and `diffs: BTreeMap<u32, String>`. Route `current.diff`, scope violation checks, and finalization (`changed_files` + `current.diff`) through it, resetting on `current_tree` change.

- [ ] **Step 5: Run tests to verify pass**

Run: `cargo test --lib loops::workspace:: loops::engine::tests::tree_diff_cache`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add src/loops/workspace.rs src/loops/engine.rs
git commit -m "feat(loops): add context/stat/numstat workspace diffs and per-tree cache"
```

---

### Task 2: Lazy, Silence-Only `WorkspaceSampler` (Stderr-Aware & Build-Dir Skips)

**Files:**
- Modify: `src/loops/engine.rs:973-1106`, `src/loops/engine.rs:273-299`, `src/loops/engine.rs:487-527`, `src/loops/engine.rs:802-835`
- Modify: `src/loops/process.rs:1131-1545`

**Interfaces:**
- Consumes: `saw_io_bytes` (`src/loops/process.rs:1430`).
- Produces:
  - `WorkspaceSampler::new(workspace, clock).with_skip_target(bool)` with `SILENT_SAMPLE_DELAY_MS: u64 = 30_000`, `last_fingerprint: Option<WorkspaceFingerprint>`, `reset_silence(now_mono_ms: u64)`, and `sample_if_silent(&mut self, silent_for_ms: u64) -> bool`.
  - `process::run_process_with_budget` passes elapsed silence since last stdout **or** stderr byte (`saw_io_bytes`) into `probe_activity` (or resets sampler via callback on stderr activity too).

- [ ] **Step 1: Write failing tests in `src/loops/engine.rs` and `src/loops/process.rs`**

```rust
#[test]
fn workspace_sampler_does_not_walk_until_30s_silent_and_skips_build_dirs() {
    // Create workspace with node_modules/foo.js and src/lib.rs.
    // WorkspaceSampler::new must leave last_fingerprint == None (0 walks).
    // sample_if_silent(29_999) == false and still None.
    // sample_if_silent(30_000) captures baseline and returns false.
    // Writing node_modules/bar.js + advance 10s -> sample_if_silent(40_000) == false.
    // Writing src/lib.rs + advance 10s -> sample_if_silent(50_000) == true.
    // reset_silence() clears baseline back to None.
}

#[test]
fn stderr_output_resets_silence_timer_for_probe_activity() {
    // Command writing only to stderr every 50ms keeps silence below threshold (probe_activity not fired as silent).
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::engine::tests::workspace_sampler_does_not_walk loops::process::tests::stderr_output_resets_silence`
Expected: FAIL.

- [ ] **Step 3: Implement lazy `WorkspaceSampler` and stderr-aware silence tracking**

- In `compute_workspace_fingerprint(root, skip_target)`: skip `.git`, `node_modules`, `.venv`, `dist`, `.next`, and skip `target` when `skip_target == true` (set `skip_target = self.sandbox.build_cache_upper().is_some()`).
- In `WorkspaceSampler`: initialize `last_fingerprint = None`, `last_extra_fingerprints = Vec::new()`; on `sample_if_silent(silent_for_ms)`: if `< 30_000` reset baselines to `None` and return `false`; on first tick `>= 30_000` capture baseline and return `false`; on subsequent `>= PROBE_SAMPLE_INTERVAL_MS` ticks compare and return `changed`.
- In `process.rs`: track `last_io_mono_ms` updated whenever `saw_io_bytes` is true (both stdout and stderr); pass `now_ms.saturating_sub(last_io_mono_ms)` into `probe_activity` (or update `probe_activity: &mut dyn FnMut(u64) -> bool` with thin wrapper for `run_process`). Update `run_interactive_stage` similarly using `now.saturating_sub(last_activity)`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::engine:: loops::process::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/engine.rs src/loops/process.rs
git commit -m "perf(loops): make WorkspaceSampler lazy, silence-gated, and stderr-aware"
```

---

### Task 3: `Confidence` Parsing, `summary_line()` Fix & `Execution.confidence`

**Files:**
- Modify: `src/loops/verdict.rs:1-111`
- Modify: `src/loops/state.rs:332-366`

**Interfaces:**
- Consumes: `parse_verdict` (`src/loops/verdict.rs`).
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)] #[serde(rename_all = "UPPERCASE")] pub enum Confidence { #[default] High, Low }`
  - `pub fn parse_confidence(text: &str) -> Confidence`
  - Updated `pub fn summary_line(text: &str) -> String` skipping trailing `VERDICT:` and immediately preceding `CONFIDENCE:` line.
  - `Execution.confidence: Option<Confidence>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).

- [ ] **Step 1: Write failing tests in `src/loops/verdict.rs` and `src/loops/state.rs`**

```rust
#[test]
fn parse_confidence_reads_line_immediately_above_verdict_and_defaults_high() {
    assert_eq!(parse_confidence("Resumo ok\nCONFIDENCE: LOW\nVERDICT: PASS\n"), Confidence::Low);
    assert_eq!(parse_confidence("Resumo ok\n**confidence: low**\n`VERDICT: PASS`"), Confidence::Low);
    assert_eq!(parse_confidence("CONFIDENCE: LOW\nOutra linha\nVERDICT: PASS"), Confidence::High);
    assert_eq!(parse_confidence("Resumo ok\nCONFIDENCE: MAYBE\nVERDICT: PASS"), Confidence::High);
    assert_eq!(parse_confidence("Resumo ok\nVERDICT: PASS"), Confidence::High);
}

#[test]
fn summary_line_skips_confidence_line_above_verdict() {
    assert_eq!(
        summary_line("Detalhes\nFluxo validado\nCONFIDENCE: LOW\nVERDICT: PASS\n"),
        "Fluxo validado"
    );
    assert_eq!(summary_line("CONFIDENCE: HIGH\nVERDICT: PASS\n"), "");
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::verdict::tests::`
Expected: FAIL.

- [ ] **Step 3: Implement `Confidence`, `parse_confidence`, `summary_line` update, and `Execution.confidence`**

In `verdict.rs`, add helper `is_confidence_line(line: &str) -> Option<Confidence>` stripping `*`, `_`, `\`` and matching `CONFIDENCE: HIGH | LOW` case-insensitively. `parse_confidence` inspects only `non_empty[last_idx - 1]` when `parse_verdict(non_empty[last_idx]).is_some()`. `summary_line` steps back past `VERDICT:` and then steps back one more line if `is_confidence_line` returns `Some(_)`. Add `confidence` to `Execution` in `src/loops/state.rs` (and update struct literals across codebase).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::verdict:: loops::state::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/verdict.rs src/loops/state.rs src/loops/engine.rs
git commit -m "feat(loops): add CONFIDENCE parsing and skip it in verdict summary_line"
```

---

### Task 4: `EventParser` Assistant Text Capture (4 Providers) & `CommandOptions` (`no_tools` / `system_prompt`)

**Files:**
- Modify: `src/loops/adapters.rs:12-142`, `src/loops/adapters.rs:184-805`
- Modify: `src/loops/engine.rs:92-113`, `src/loops/engine.rs:860-940`

**Interfaces:**
- Consumes: JSONL stream formats in `tests/fixtures/loop/{claude,agy,pi,opencode}_ok.jsonl`.
- Produces:
  - `pub struct CommandOptions<'a> { pub no_tools: bool, pub system_prompt: Option<&'a str> }`
  - `pub fn command_with_options(p: Provider, model: Option<&str>, prompt: &str, opts: CommandOptions<'_>) -> Result<AdapterCommand>` (`command(...)` delegates with defaults).
  - `AdapterResult.response_text: Option<String>` and `StageResult.response_text: Option<String>`.

- [ ] **Step 1: Write failing tests in `src/loops/adapters.rs`**

```rust
#[test]
fn command_with_options_adds_no_tools_and_system_prompt_for_claude_and_pi() {
    // Claude: appends --tools "" --system-prompt <sys>; rejects NUL or > 128 KiB system_prompt.
    // Pi: appends --no-tools --system-prompt <sys>; rejects NUL.
    // Agy / Opencode: unchanged argv (no unsupported flags added).
}

#[test]
fn event_parser_captures_response_text_for_all_four_providers() {
    // claude_ok.jsonl -> captures result.result; when is_error=true -> response_text is None.
    // agy_ok.jsonl -> captures result.response on SUCCESS; non-SUCCESS -> response_text is None.
    // pi_ok.jsonl -> concatenates ONLY type=="text" blocks from last assistant message_end (excludes type=="thinking").
    // opencode multi-step JSONL -> step 1 text ("Checking...") + step_start + step 2 text ("Final\nVERDICT: PASS")
    //   captures ONLY step 2 text ("Final\nVERDICT: PASS").
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::adapters::tests::command_with_options loops::adapters::tests::event_parser_captures`
Expected: FAIL.

- [ ] **Step 3: Implement `command_with_options` and `EventParser` text capture in `src/loops/adapters.rs` & wire `StageResult.response_text` in `src/loops/engine.rs`**

- Add `MAX_SYSTEM_PROMPT_BYTES: usize = 128 * 1024`; validate no NUL bytes and `<= MAX_SYSTEM_PROMPT_BYTES`.
- In `EventParser`:
  - `claude`: capture `result.result` when `is_error != Some(true)`; also track last `type == "assistant"` text blocks as fallback.
  - `agy`: capture `result.response` when `status == Some("SUCCESS")`; also accumulate `step_update` `agent_response` `text_delta` as fallback.
  - `pi`: on `message_end` (`role == "assistant"` and `stopReason` not `"error"|"aborted"`), join `message.content` blocks where `type == "text"`.
  - `opencode`: clear current step buffer on `step_start`, append `part.text` on `type == "text"`, commit non-empty buffer to `opencode_last_text` on `step_finish` (or end).
- Propagate `parsed.response_text` into `StageResult.response_text` in `ProcessStageRunner::run_inner`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::adapters::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/adapters.rs src/loops/engine.rs
git commit -m "feat(loops): capture assistant response_text across providers and support no_tools"
```

---

### Task 5: `diff_only` Reviewer Stage, Transport-Aware Inline Prompt, Isolated Empty Dir & 1x Tool Fallback

**Files:**
- Modify: `src/loops/workflow.rs:71-98`, `src/loops/workflow.rs:381-416`, `src/loops/workflow.rs:594-617`, `src/loops/workflow.rs:1197-1850`
- Modify: `src/loops/models.rs:400-425`, `src/loops/models.rs:539-565`
- Modify: `src/loops/adapters.rs:927-1005`
- Modify: `src/loops/sandbox.rs:61-100`, `src/loops/sandbox.rs:535-600`, `src/loops/sandbox.rs:1095-1155`
- Modify: `src/loops/engine.rs:115-145`, `src/loops/engine.rs:732-940`, `src/loops/engine.rs:3293-3485`, `src/loops/engine.rs:3794-4040`
- Modify: `src/loops/cli.rs:3290-3325` (`interactive_providers`)
- Modify: `assets/loops/roles/reviewer.md`, `assets/loops/workflows/worker-reviewer.toml`, `assets/loops/workflows/planner-worker-reviewer.toml`, `assets/loops/workflows/worker-reviewer-critic.toml`

**Interfaces:**
- Consumes: Task 1 (`diff_with_context`, `diff_stat_all`, `TreeDiffCache`), Task 2 (`WorkspaceSampler`), Task 3 (`Confidence`, `parse_confidence`, `Execution.confidence`), Task 4 (`command_with_options`, `StageResult.response_text`).
- Produces:
  - `Stage.diff_only: bool` (`STAGE_KEYS`: `"diff_only"`).
  - `pub struct DiffOnlyPromptInput<'a>` and `pub fn build_diff_only_prompt(...) -> (String, bool /* diff_truncated */)` (`src/loops/adapters.rs`).
  - `pub fn run_level_reads_for_stage(run_dir: &Path, stage: &Stage) -> Vec<(String, PathBuf)>` (preserves `resume.md`, omits `campaign-context.md` when `stage.diff_only` unless listed in `stage.reads`).
  - `Engine::run` tracks `last_review_confidence: Option<Confidence>` and `last_diff_truncated: bool` (consumed by Task 10).

- [ ] **Step 1: Write failing tests covering schema, transport budgets, fallback, isolated dir, and 1x tool re-review**

```rust
// workflow.rs:
#[test]
fn diff_only_validation_rejects_command_edits_and_missing_writes() { /* ... */ }

// adapters.rs:
#[test]
fn build_diff_only_prompt_enforces_80k_for_agy_and_200k_for_stdin_and_sets_truncated_flag() {
    // 120 KiB diff -> stdin cap (200 KiB): diff_truncated == false, total <= 200*1024.
    // Same diff -> agy cap (80 KiB): diff_truncated == true, total <= 80*1024, contains "--stat" and "[tchelvis: diff truncado]".
}

// engine.rs:
#[test]
fn diff_only_cross_provider_fallback_claude_to_agy_rerenders_prompt_under_80k() {
    // Review Focus #1: claude candidate fails (triggers fallback to agy) on a 120 KiB diff;
    // agy receives prompt <= 80 KiB (never hits MAX_AGY_PROMPT_BYTES).
}

#[test]
fn diff_only_keeps_resume_md_drops_campaign_context_and_includes_prior_review_on_cycle2() { /* ... */ }

#[test]
fn diff_only_in_criticless_workflow_runs_one_tool_fallback_on_low_confidence_or_truncation() {
    // worker-reviewer (review.on_pass = "done"):
    // Attempt 1 (diff_only) returns CONFIDENCE: LOW + VERDICT: PASS -> engine runs Attempt 2 with diff_only=false (tools enabled),
    // and accepts Attempt 2 verdict without looping a 3rd time.
}

#[test]
fn diff_only_toolless_claude_uses_isolated_ro_temp_dir_and_skips_post_snapshot() { /* ... */ }

#[test]
fn diff_only_tool_capable_agy_falls_back_to_out_file_if_stdout_lacks_verdict() { /* ... */ }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::workflow::tests::diff_only loops::adapters::tests::build_diff_only loops::engine::tests::diff_only`
Expected: FAIL.

- [ ] **Step 3: Implement `diff_only` schema, prompt builder, sandbox isolation, and engine wiring**

- Register `diff_only` in `workflow.rs` (`STAGE_KEYS`, `Stage`, `UnresolvedStage`, validation) and forward it in `models::resolve_workflow`.
- Add `build_diff_only_prompt` with exact budgets: `AGY_DIFF_ONLY_MAX_BYTES = 80 * 1024`, `STDIN_DIFF_ONLY_MAX_BYTES = 200 * 1024`; priority order: (1) role/contract + `passed_gates` + `resume.md`, (2) `input.md` (cap `24 KiB`) + `design.md` (cap `16 KiB`), (3) latest archived `c<k>-<writes>` via `parse_cycle_artifact` (cap `8 KiB`), (4) `diff_stat_all`, (5) `diff_with_context(tree, 8)` truncated at UTF-8/line boundary with `[tchelvis: diff truncado]`.
- In `ProcessStageRunner::run_inner`: when `req.diff_only_active`:
  - Always run headless (ignore `ExecutionMode::Interactive`).
  - For `Provider::Claude | Provider::Pi`: pass `CommandOptions { no_tools: true, system_prompt: Some(diff_only_system_prompt) }`, create an empty `ProbeTempDir` (`run_dir`/scratch) mounted `--ro-bind` in `BwrapSandbox` (via `wrap_for_provider_readonly_empty` omitting `workspace_cache_overlays`), skip `WorkspaceSampler`.
  - For `Provider::Agy | Provider::Opencode`: pass inline contract in prompt; run normally in workspace.
- In `Engine::run`:
  - Render prompt per candidate transport inside the `candidates` loop (`engine.rs:3405`) when `diff_only_active`.
  - Skip `prepare_exchange` and post-stage `snapshot()` only when `diff_only_active` and `matches!(choice.provider, Provider::Claude | Provider::Pi)` (and `bwrap` isolated temp dir).
  - Collect output from `result.response_text` (enforcing `MAX_ARTIFACT_BYTES` + `redact_loop_text`); for `agy`/`opencode`, if `parse_verdict` returns `None` and `.tchelvis-loop/out/<writes>` exists, fall back to `collect_output`.
  - Parse `Confidence` via `parse_confidence`, store on `Execution.confidence`, update `last_review_confidence` and `last_diff_truncated`.
  - If `stage.diff_only && stage.on_pass.as_deref() == Some("done") && verdict == Verdict::Pass && (confidence == Confidence::Low || diff_truncated)` and `!tool_fallback_used`: set `tool_fallback_used = true`, write L1 review to `.tchelvis-loop/in/l1-review.md`, and re-run the same stage once with `diff_only_active = false`.
- Update `assets/loops/roles/reviewer.md` (document `CONFIDENCE: HIGH | LOW` above `VERDICT:`) and add `diff_only = true` to `review` in the 3 presets. Update `interactive_providers()` in `cli.rs` to skip `diff_only` stages.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::workflow:: loops::adapters:: loops::engine:: loops::models::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/workflow.rs src/loops/models.rs src/loops/adapters.rs src/loops/sandbox.rs src/loops/engine.rs src/loops/cli.rs assets/loops/roles/reviewer.md assets/loops/workflows/
git commit -m "feat(loops): add diff_only L1 reviewer with isolated execution and 1x tool fallback"
```

---

### Task 6: Preflight `deferred` Bucket for `escalate` (Cycle 2+) & `start_cycle` Awareness

**Files:**
- Modify: `src/loops/preflight.rs:97-223`
- Modify: `src/loops/cli.rs:3504-3675`, `src/loops/cli.rs:3841-3995`, `src/loops/cli.rs:5136-5152`, `src/loops/cli.rs:5596-5615`

**Interfaces:**
- Consumes: `Workflow`, `Stage.escalate`.
- Produces:
  - `SplitProbeTargets { pub required: Vec<ProbeTarget>, pub deferred: Vec<ProbeTarget>, pub fallback_only: Vec<ProbeTarget> }`.
  - `pub fn probe_targets_split_for_start(workflow: &Workflow, start_cycle: u32, start_stage: Option<&str>) -> SplitProbeTargets` (`probe_targets_split(wf)` calls `probe_targets_split_for_start(wf, 1, None)`).

- [ ] **Step 1: Write failing tests in `src/loops/preflight.rs` and `src/loops/cli.rs`**

```rust
#[test]
fn probe_targets_split_defers_future_escalations_and_promotes_on_resume_cycle() {
    // Workflow with primary haiku, escalate cycle 2 -> sonnet, cycle 3 -> opus, fallback -> pi:glm.
    // start_cycle = 1 -> required=[haiku], deferred=[sonnet, opus], fallback_only=[pi:glm].
    // start_cycle = 2 -> required=[haiku, sonnet], deferred=[opus], fallback_only=[pi:glm].
}

#[test]
fn preflight_fails_hard_on_deferred_level1_auth_error_but_skips_level3_probe() {
    // Broken auth on deferred escalate model aborts run_three_level_preflight;
    // Healthy auth on deferred model without evidence skips Level-3 probe in loop run.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::preflight::tests::probe_targets_split_defers loops::cli::tests::preflight_fails_hard_on_deferred`
Expected: FAIL.

- [ ] **Step 3: Implement `deferred` bucket in `src/loops/preflight.rs` and wire into `src/loops/cli.rs`**

- Put `stage.escalate` entries with `esc.from_cycle > start_cycle` into `deferred` (deduplicated against `required`).
- In `run_three_level_preflight` (`cli.rs`): run Level-1 free checks on `deferred` with **hard failure** (`format_plan_failures`, same as `required`), include `deferred` in `preflight_all_paused`, and exclude `deferred` from `to_probe` (Level 3) during `loop run` / `loop resume`. Keep `cmd_check --live` probing `deferred` targets as well. Pass `start_cycle` and `start_stage` from `cmd_resume_one`. Update existing preflight unit tests expecting `escalate` in `required`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::preflight:: loops::cli::tests::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/preflight.rs src/loops/cli.rs
git commit -m "perf(loops): defer Level-3 preflight probes for cycle 2+ escalations while keeping Level-1 hard checks"
```

---

## Wave 2 — Deterministic Auto-Fix + Fast-Gate

### Task 7: `AutofixMode` Schema, `repo_choices_digest` Integration & Transactional `bwrap` Autofix Runner

**Files:**
- Modify: `src/loops/workflow.rs:71-98`, `src/loops/workflow.rs:381-416`, `src/loops/workflow.rs:594-617`, `src/loops/workflow.rs:1197-1850`
- Modify: `src/loops/models.rs:349-586`, `src/loops/models.rs:784-867`
- Modify: `src/loops/engine.rs:2523-3155`
- Modify: `src/loops/cli.rs:4520-4555`

**Interfaces:**
- Consumes: Task 1 (`TreeDiffCache`), `prepare_exchange` (`src/loops/artifacts.rs:198`), `wrap_for_command` (`src/loops/sandbox.rs:602`), `find_scope_violations_with_ignore` (`src/loops/engine.rs`), `infra::classify_error`.
- Produces:
  - `#[derive(Debug, Clone, PartialEq, Eq, Default)] pub enum AutofixMode { #[default] Off, Auto, Command(String) }` with custom Serde (`false` -> `Off`, `true` -> `Auto`, non-empty `String` -> `Command`).
  - `Stage.autofix: AutofixMode` (`STAGE_KEYS`: `"autofix"`, command stages only).
  - `repo_choices_digest_with_repo(resolution, repo_root: Option<&Path>)` hashing `st.autofix` and base `.loops/autofix.sh` (only when `resolution.needs_confirmation()` is already true for presets; custom `autofix = "<cmd>"` in repo workflow triggers confirmation).

- [ ] **Step 1: Write failing tests in `src/loops/workflow.rs`, `src/loops/models.rs`, and `src/loops/engine.rs`**

```rust
// workflow.rs:
#[test]
fn autofix_parses_false_true_and_command_and_rejects_llm_or_empty() { /* ... */ }

// models.rs:
#[test]
fn repo_choices_digest_hashes_autofix_command_and_base_autofix_sh_without_forcing_confirm_on_presets() { /* ... */ }

// engine.rs (Review Focus #2):
#[test]
fn autofix_filters_deleted_and_symlinks_refuses_worker_modified_autofix_sh_and_rolls_back_scope_breach() {
    // 1. Deleted file + symlink in changed_files are NOT written into changed-files.nul.
    // 2. Worker modifies .loops/autofix.sh -> autofix refuses to execute it and logs warning.
    // 3. Autofix edits file outside allowed_files -> engine restores pre_autofix_tree, logs warning,
    //    proceeds to checks WITHOUT escalating SCOPE_VIOLATION.
    // 4. Clean autofix edit updates current_tree, clears passed_gates, does NOT push a separate Execution row,
    //    and prepends "[tchelvis: autofix formatou ...]" to gate.log if checks subsequently fail.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::workflow::tests::autofix loops::models::tests::repo_choices_digest_hashes_autofix loops::engine::tests::autofix_filters`
Expected: FAIL.

- [ ] **Step 3: Implement `AutofixMode`, `repo_choices_digest` hashing, and transactional `autofix` runner in `src/loops/engine.rs`**

- Parse `autofix` in `workflow.rs` (bool `false`/`true` or non-empty string `<= MAX_COMMAND_BYTES`, no NUL; reject on LLM stages). Forward in `models::resolve_workflow`.
- In `Engine::run` command-stage branch (before `checks` loop):
  - When `stage.autofix != AutofixMode::Off`:
    - Fetch `changed_files` from `TreeDiffCache` and filter to existing regular non-symlink paths in `workspace.path()`. If empty, skip.
    - Write NUL-delimited list to `.tchelvis-loop/in/changed-files.nul` via `prepare_exchange` (`O_NOFOLLOW`) and set `TCHELVIS_CHANGED_FILES=.tchelvis-loop/in/changed-files.nul` on `SandboxedCommand.env` after `wrap_for_command`.
    - For `AutofixMode::Auto`: if base repo `.loops/autofix.sh` exists, is regular non-symlink, and is **not** in `changed_files`, run `sh .loops/autofix.sh`; otherwise run built-in offline single-file formatters via `xargs -0 --` (`rustfmt --edition <from_Cargo_toml_or_2021>`, `ruff format`, `./node_modules/.bin/biome format --write` or `./node_modules/.bin/prettier --write`, `gofmt -w`; never `cargo clippy --fix`, never `npx`/`uvx`; exit 0 if binary absent).
    - Timeout: `min(60s, stage_remaining)`. Log to `logs/c{cycle}-{exec_seq:02}-{stage.id}-autofix.log`. If `infra::classify_error` pauses, end run as `RunStatus::Paused`; formatter exit != 0 is non-fatal.
    - Snapshot `post_autofix_tree`; if mutated, verify every changed path between `pre_autofix_tree` and `post_autofix_tree` is in the filtered worker files, passes `find_scope_violations_with_ignore`, and excludes `.gitattributes`/`.gitmodules`. On breach: `workspace.restore(&pre_autofix_tree)` + append warning to autofix log. If clean: update `current_tree`, invalidate `TreeDiffCache`, `passed_gates.clear()`, and use `post_autofix_tree` as `prev_tree` for the post-`checks` `edits = false` check. Do NOT push a separate `Execution` row.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::workflow:: loops::models:: loops::engine::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/workflow.rs src/loops/models.rs src/loops/engine.rs src/loops/cli.rs
git commit -m "feat(loops): add transactional sandboxed autofix inside gate stages"
```

---

### Task 8: Preset Fast-Gate Ordering, `gate_retries = 1` & Worker ↔ Gate Deduplication Prompt

**Files:**
- Modify: `src/loops/adapters.rs:927-1005`
- Modify: `src/loops/engine.rs:3370-3385`
- Modify: `assets/loops/roles/worker.md`
- Modify: `assets/loops/workflows/worker-reviewer.toml`, `assets/loops/workflows/planner-worker-reviewer.toml`, `assets/loops/workflows/worker-reviewer-critic.toml`

**Interfaces:**
- Consumes: Task 7 (`autofix = true`).
- Produces:
  - `pub struct UpcomingGate { pub stage_id: String, pub checks: Vec<String> }` passed as `upcoming_gate: Option<&UpcomingGate>` to `build_prompt` (or `build_prompt_with_gate`).

- [ ] **Step 1: Write failing tests in `src/loops/adapters.rs` and `src/loops/workflow.rs`**

```rust
#[test]
fn build_prompt_includes_upcoming_gate_summary_only_for_editing_stages() {
    // edits = true with custom checks -> renders "## Gate determinístico seguinte" with bounded commands (<= 240 chars each).
    // edits = true with preset polyglot gate (> 300 chars with "elif [ -f Cargo.toml ]") -> renders concise 1-line summary instead of 600-byte shell blob.
    // edits = false -> omits upcoming gate section.
}

#[test]
fn preset_workflows_enable_autofix_gate_retries_1_and_lint_before_test_in_js() {
    // Parse worker-reviewer, planner-worker-reviewer, worker-reviewer-critic:
    // gate.autofix == AutofixMode::Auto, gate.gate_retries == 1, JS lint runs before test.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::adapters::tests::build_prompt_includes_upcoming loops::workflow::tests::preset_workflows_enable_autofix`
Expected: FAIL.

- [ ] **Step 3: Implement upcoming gate prompt injection and update presets & `worker.md`**

- In `Engine::run`: when `stage.edits` and `stage.next` resolves to a command stage, build `UpcomingGate` (if the command is the preset polyglot `if [ -f .loops/gate.sh ] ... elif [ -f Cargo.toml ]`, pass concise `"gate automático do projeto (autofix + build/lint/test)"`; otherwise sanitize & truncate each check to `MAX_PASSED_GATE_CMD_CHARS = 240`).
- In `assets/loops/roles/worker.md`: update rule 4 to run targeted/unit checks on modified behavior and leave full build/lint/test suites to the deterministic `gate` when listed.
- In all 3 presets: set `autofix = true`, `gate_retries = 1`, and reorder JS branch to run `lint`/`build` before `test`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::adapters:: loops::workflow:: loops::engine::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/adapters.rs src/loops/engine.rs assets/loops/roles/worker.md assets/loops/workflows/
git commit -m "feat(loops): enable preset autofix/gate_retries=1 and deduplicate worker vs gate checks"
```

---

## Wave 3 — Lazy Critic (Conditional L2)

### Task 9: `on_escalate`, `[stages.when]` (`StageCondition`), `[critic].sensitive_paths` & Graph/Preflight Validation

**Files:**
- Modify: `src/loops/workflow.rs:71-98`, `src/loops/workflow.rs:381-416`, `src/loops/workflow.rs:594-617`, `src/loops/workflow.rs:1197-2065`
- Modify: `src/loops/config.rs:620-750`, `src/loops/config.rs:840-875`
- Modify: `src/loops/models.rs:400-425`, `src/loops/models.rs:539-565`
- Modify: `src/loops/preflight.rs:128-218`
- Modify: `assets/loops/workflows/worker-reviewer-critic.toml`

**Interfaces:**
- Consumes: Task 6 (`SplitProbeTargets.deferred`).
- Produces:
  - `#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)] pub struct StageCondition { pub on_low_confidence: bool, pub on_truncated_diff: bool, pub paths: Vec<String>, pub min_diff_lines: Option<usize>, pub min_diff_files: Option<usize> }`
  - `Stage.on_escalate: Option<String>`, `Stage.when: Option<StageCondition>` (`STAGE_KEYS`: `"on_escalate"`, `"when"`).
  - `ProjectCriticConfig { pub sensitive_paths: Vec<String> }` on `ProjectLoopsConfig` / `RawProjectLoopsConfig` (`[critic]` section in `.loops/config.toml`).
  - `probe_targets_split_for_start` classifies conditional (`when.is_some()` or `on_escalate`-only) stage primary models into `deferred` (unless `start_stage` targets them directly).

- [ ] **Step 1: Write failing tests in `src/loops/workflow.rs`, `src/loops/config.rs`, and `src/loops/preflight.rs`**

```rust
// workflow.rs:
#[test]
fn on_escalate_and_when_validation_rejects_cycles_done_target_and_first_stage_when() {
    // 1. on_escalate = "done" -> error; on_escalate on non-verdict_gate -> error; self-target -> error.
    // 2. review --on_escalate--> critic --on_escalate--> review (cycle without cycle increment) -> error.
    // 3. [stages.when] on first stage -> error; [stages.when] with no triggers set -> error.
    // 4. Preset worker-reviewer-critic parses cleanly with review.on_escalate == Some("critic") and critic.when == Some(...).
}

// config.rs:
#[test]
fn project_loops_config_parses_critic_sensitive_paths() {
    // "[critic]\nsensitive_paths = [\"**/auth/**\", \"Cargo.toml\"]" parses cleanly.
}

// preflight.rs:
#[test]
fn probe_targets_split_defers_conditional_critic_primary_unless_start_stage() { /* ... */ }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::workflow::tests::on_escalate loops::config::tests::project_loops_config_parses_critic loops::preflight::tests::probe_targets_split_defers_conditional`
Expected: FAIL.

- [ ] **Step 3: Implement schema, DFS cycle detection, `.loops/config.toml` `[critic]`, preflight classification, and preset update**

- In `workflow.rs`: parse `on_escalate` and `[stages.when]`; include `on_escalate` in unknown-target check, forward BFS, reverse reachability from `"done"`, and a 3-color DFS cycle check over `{next, on_pass, on_escalate}` (rejecting any cycle that does not pass through `on_retry`/`on_fail`).
- Forward `on_escalate` and `when` in `models::resolve_workflow`.
- In `preflight.rs`: include `st.on_escalate` in BFS; classify stages with `st.when.is_some()` or reachable only via `on_escalate` into `deferred` (unless `start_stage == Some(st.id.as_str())`).
- Update `assets/loops/workflows/worker-reviewer-critic.toml` with `review.diff_only = true`, `review.on_escalate = "critic"`, and `critic` `[stages.when]` (`on_low_confidence = true`, `on_truncated_diff = true`, `min_diff_lines = 400`, `min_diff_files = 10`, `paths = []`).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::workflow:: loops::config:: loops::models:: loops::preflight::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/workflow.rs src/loops/config.rs src/loops/models.rs src/loops/preflight.rs assets/loops/workflows/worker-reviewer-critic.toml
git commit -m "feat(loops): add on_escalate, stages.when schema, DAG cycle validation, and lazy critic preset"
```

---

### Task 10: Lazy Critic Engine Execution, Sticky/Resume Continuity & Consumer Fixes

**Files:**
- Modify: `src/loops/engine.rs:1676-1686`, `src/loops/engine.rs:2100-2200`, `src/loops/engine.rs:3293-3310`, `src/loops/engine.rs:3942-4055`
- Modify: `src/loops/routing.rs:43-116`
- Modify: `src/loops/state.rs:652-700`
- Modify: `src/loops/cli.rs:490-550`, `src/loops/cli.rs:4678-4715`, `src/loops/cli.rs:4827-4870`, `src/loops/cli.rs:5680-5770`, `src/loops/cli.rs:6420-6435`
- Modify: `src/loops/campaign_cli.rs:680-710`
- Modify: `src/loops/report.rs` (render `"SKIPPED"` cleanly)

**Interfaces:**
- Consumes: Task 1 (`diff_numstat`, `TreeDiffCache`), Task 5 (`last_review_confidence`, `last_diff_truncated`), Task 9 (`Stage.on_escalate`, `Stage.when`, `ProjectCriticConfig.sensitive_paths`).
- Produces:
  - `FrozenRunConfig.{sticky_stages: Vec<String>, force_start_stage: bool}` (`#[serde(default)]`).
  - `Engine::with_resume_continuity(sticky_stages: Vec<String>, force_start_stage: bool)` and `EngineConfig.critic_sensitive_paths: Vec<String>`.
  - `routing.rs` neutral handling of `"SKIPPED"` and `"ESCALATE"`; `state::sum_usage` skipping `"SKIPPED"`; `campaign_cli.rs` `review_approved` accepting `critic` `PASS`.

- [ ] **Step 1: Write failing tests across `engine.rs`, `routing.rs`, `state.rs`, `cli.rs`, and `campaign_cli.rs`**

```rust
// engine.rs:
#[test]
fn lazy_critic_skips_clean_small_diff_and_preserves_review_summary() {
    // review returns PASS + CONFIDENCE: HIGH on 10-line diff -> critic records outcome="SKIPPED", provider=None,
    // RunState.status == Pass, RunState.summary == review's summary.
}

#[test]
fn lazy_critic_triggers_on_low_confidence_truncated_diff_sensitive_path_size_or_on_escalate() {
    // Verify each trigger independently (including rename touching sensitive path and on_escalate forcing run).
}

#[test]
fn lazy_critic_sticky_reruns_on_cycle2_after_critic_retry_and_across_resume() {
    // Review Focus #3:
    // 1. Cycle 1 critic emits RETRY -> Cycle 2 small diff + review PASS HIGH -> critic MUST run (not skipped).
    // 2. Resumed engine with sticky_stages=["critic"] or force_start_stage=true -> critic MUST run (not skipped).
}

// routing.rs:
#[test]
fn routing_treats_skipped_and_escalate_as_neutral_without_auto_demoting() { /* ... */ }

// state.rs:
#[test]
fn sum_usage_ignores_skipped_executions_without_marking_partial() { /* ... */ }

// cli.rs & campaign_cli.rs (Review Focus #3 & #5):
#[test]
fn compute_resume_point_advances_on_skipped_and_routes_escalate_to_on_escalate() { /* ... */ }

#[test]
fn campaign_review_approved_accepts_critic_pass_after_reviewer_escalate() { /* ... */ }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::engine::tests::lazy_critic loops::routing::tests::routing_treats_skipped loops::state::tests::sum_usage_ignores_skipped loops::cli::tests::compute_resume_point_advances loops::campaign_cli::tests::campaign_review_approved`
Expected: FAIL.

- [ ] **Step 3: Implement lazy evaluation, sticky/resume propagation, and all 5 consumer fixes**

- In `Engine::run`:
  - Track `sticky_stages: BTreeSet<String>`, `entered_via_escalate: bool`, `force_start_stage: bool`, `last_verdict_summary: String`.
  - Before executing a stage with `stage.when.is_some()`: if `!entered_via_escalate && !force_start_stage && !sticky_stages.contains(&stage.id)` and `when` does not match (`on_low_confidence`, `on_truncated_diff`, `paths ∪ critic_sensitive_paths` via `pattern_matches_path` over `diff_numstat.touched_paths`, `added+deleted > min_diff_lines`, `non_noisy_files > min_diff_files`): push `Execution { outcome: "SKIPPED", provider: None, model: None, usage: Usage::default(), error: None, verdict: None, ... }`, advance to `stage.on_pass` (or `stage.next`), and on `"done"` pass `last_verdict_summary` to `end_run`.
  - Reset `entered_via_escalate = false` and `force_start_stage = false` after consuming.
  - On `Verdict::Escalate`: if `stage.on_escalate` is `Some(target)`, push `Execution { outcome: "ESCALATE", verdict: Some(Verdict::Escalate), .. }`, set `entered_via_escalate = true`, `current_stage_id = target`, continue (do not end run).
  - On `Verdict::Retry`: insert `stage.id` into `sticky_stages`.
- Fix `routing.rs` (`failure_kind_for_execution` returns `None` for `"SKIPPED" | "ESCALATE"`; `consecutive_non_infra_failures` skips both), `engine.rs` (`infra_failure_provider` ignores `"SKIPPED"`), `state.rs` (`sum_usage` skips `"SKIPPED"`), `cli.rs` (`compute_resume_point` advances `"SKIPPED"` and maps `"ESCALATE"` to `on_escalate` when present; `cmd_resume_one` populates `sticky_stages` and `force_start_stage`; `cmd_run` wires `project_cfg.critic.sensitive_paths`), `campaign_cli.rs` (track last non-`"SKIPPED"` verdict from `"reviewer"` or `"critic"`).

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::engine:: loops::routing:: loops::state:: loops::cli:: loops::campaign_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/engine.rs src/loops/routing.rs src/loops/state.rs src/loops/cli.rs src/loops/campaign_cli.rs src/loops/report.rs
git commit -m "feat(loops): implement lazy critic execution, resume continuity, and consumer fixes"
```

---

## Wave 4 — Healthy Silence + Non-Destructive Stall Warning

### Task 11: `warn_stall_secs`, Unified Activity (`stderr` + `cpu_progress -> pulse`) & Foreground / `live_watch` Warning

**Files:**
- Modify: `src/loops/config.rs:924-1220`
- Modify: `src/loops/workflow.rs:55-69`, `src/loops/workflow.rs:475-505`, `src/loops/workflow.rs:625-650`, `src/loops/workflow.rs:1100-1135`, `src/loops/workflow.rs:2195-2215`
- Modify: `src/loops/models.rs:570-590`
- Modify: `src/loops/process.rs:1430-1545`
- Modify: `src/loops/engine.rs:1108-1126`, `src/loops/engine.rs:2288-2315`
- Modify: `src/loops/live_watch.rs:58-77`, `src/loops/live_watch.rs:198-350`
- Modify: `src/loops/cli.rs:4678-4715`, `src/loops/cli.rs:6362-6385`

**Interfaces:**
- Consumes: Task 2 (`saw_io_bytes`), `TomlDuration::to_secs_allow_zero` (`src/loops/config.rs:661`).
- Produces:
  - `pub const DEFAULT_WARN_STALL_SECS: u64 = 300;`
  - `LoopsConfig.warn_stall_secs: u64` (`#[serde(default = "default_warn_stall_secs")]`).
  - `Workflow.warn_stall_secs: Option<u64>` (`WORKFLOW_KEYS`: `"warn_stall_secs"`).
  - `pub fn effective_warn_stall_secs(wf: &Workflow, config_default: u64) -> u64` (returns `0` if inherited `>= wf.stall_secs`; explicit workflow `>= stall_secs` is rejected at parse time).
  - `FrozenRunConfig.warn_stall_secs: u64` (`#[serde(default)]`) and `EngineConfig.warn_stall_secs: u64`.

- [ ] **Step 1: Write failing tests in `src/loops/workflow.rs`, `src/loops/process.rs`, `src/loops/engine.rs`, and `src/loops/live_watch.rs`**

```rust
// workflow.rs (Review Focus #5):
#[test]
fn warn_stall_secs_rejects_explicit_ge_stall_but_silently_disables_inherited_for_legacy_workflows() {
    // Explicit "stall_secs = 60\nwarn_stall_secs = 60" -> parse error.
    // Legacy workflow "stall_secs = 60" (warn_stall_secs omitted) -> parses ok,
    // effective_warn_stall_secs(&wf, 300) == 0.
    // Workflow "stall_secs = 600" (omitted) -> effective_warn_stall_secs(&wf, 300) == 300.
}

// process.rs:
#[test]
fn process_cpu_progress_and_stderr_invoke_activity_pulse() {
    // Silent child burning CPU (no stdout) invokes on_activity / pulse(true).
    // Child writing only to stderr invokes on_activity / pulse(true).
}

// engine.rs & live_watch.rs:
#[test]
fn live_watch_shows_silence_warning_when_idle_exceeds_warn_stall_secs() { /* ... */ }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib loops::workflow::tests::warn_stall_secs loops::process::tests::process_cpu_progress loops::live_watch::tests::live_watch_shows_silence`
Expected: FAIL.

- [ ] **Step 3: Implement `warn_stall_secs`, `pulse(true)` on stderr/CPU, foreground stderr warning, and `live_watch` display**

- Add `warn_stall_secs` to `LoopsConfig`, `Workflow`/`UnresolvedWorkflow`, `models::resolve_workflow`, `FrozenRunConfig`, and `EngineConfig`.
- In `process.rs`: whenever `saw_io_bytes` (stdout or stderr) or `cpu_delta >= cpu_delta_threshold_ms`, invoke `pulse(true)` (keep `probe_activity` or add dedicated `on_activity` callback so `state.last_activity_at_ms` stays fresh for CPU-busy silent builds).
- In `Engine::run` heartbeat loop: when `caller.is_none()` and `warn_stall_secs > 0`, track `warned_stage_started_ms: Option<i64>` — emit 1 stderr line when `now_ms - last_activity_at_ms >= warn_stall_secs * 1000`, clear if `last_activity_at_ms` advances; never kill the run.
- In `live_watch.rs`: compute `idle_ms = now_ms - state.last_activity_at_ms` and render a silence notice line when `idle_ms >= warn_stall_ms`.

- [ ] **Step 4: Run tests to verify pass**

Run: `cargo test --lib loops::workflow:: loops::config:: loops::process:: loops::live_watch:: loops::engine::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/loops/config.rs src/loops/workflow.rs src/loops/models.rs src/loops/process.rs src/loops/engine.rs src/loops/live_watch.rs src/loops/cli.rs
git commit -m "feat(loops): add warn_stall_secs, unified CPU/stderr activity pulse, and foreground silence alerts"
```

---

### Task 12: `orch.db` Auto-Cancelling Warning Lifecycle & Daemon `watch_loops` Detection

**Files:**
- Modify: `src/orch/store.rs:1931-2000`, `src/orch/store.rs:2944-3143`
- Modify: `src/loops/watch.rs:66-215`, `src/loops/watch.rs:491-525`
- Modify: `src/loops/cli.rs:6636-6676`, `src/loops/cli.rs:7132-7166`
- Modify: `src/daemon.rs:465`, `src/daemon.rs:627` (pass persistent `HeartbeatStallTracker` across ticks)

**Interfaces:**
- Consumes: Task 11 (`effective_warn_stall_secs`, `FrozenRunConfig.warn_stall_secs`, `state.last_activity_at_ms`).
- Produces:
  - `OrchStore::record_loop_warning(&self, run_id: &str, msg_id: &str, caller_terminal: &str, body: &str, now_ms: i64) -> Result<bool>`
  - `OrchStore::ack_loop_warnings(&self, run_id: &str, caller_terminal: Option<&str>, now_ms: i64) -> Result<usize>`
  - `pub struct HeartbeatStallTracker` (in `src/loops/watch.rs`, keyed by `run_id -> (i64 /* heartbeat_at_ms */, Instant)` with `HEARTBEAT_STALL_SECS = 120`) and `watch_loops_with_tracker(...)` (`watch_loops` delegates with ephemeral tracker so existing unit tests keep passing).

- [ ] **Step 1: Write failing tests in `src/orch/store.rs`, `src/loops/watch.rs`, and `src/loops/cli.rs`**

```rust
// orch/store.rs:
#[test]
fn record_loop_warning_creates_active_run_bypasses_grace_skips_requeue_and_acks_cleanly() {
    // 1. Insert warning for RUNNING loop (no prior runs row) -> succeeds (FK valid), runs.status == "active".
    // 2. Immediately visible in pending_pointer_targets (bypasses 30s LOOP_NOTIFY_GRACE_MS).
    // 3. After mark_pointer_delivered + 60s -> requeue_expired_pointers_detailed does NOT requeue msg_loop_warn_*.
    // 4. Does NOT alter loop_runs.notify_state.
    // 5. ack_loop_warnings acknowledges all msg_loop_warn_<run_id>_% without touching msg_loop_<run_id>.
    // 6. record_loop_final updates runs.status == "completed" and auto-acks any remaining msg_loop_warn_*.
}

// loops/watch.rs (Review Focus #4):
#[test]
fn watch_loops_emits_one_warning_on_silent_stage_and_auto_cancels_on_recovery() {
    // Healthy run (idle < warn_stall_secs) -> 0 messages.
    // Silent run (idle >= warn_stall_secs, live caller) -> inserts 1 msg_loop_warn_<id>_<started_at_ms>; run stays RUNNING.
    // Second tick still silent -> dedup, still 1 message.
    // Activity resumes (last_activity_at_ms updated) -> auto-acks pending msg_loop_warn_*.
}

#[test]
fn watch_loops_monotonic_heartbeat_stall_ignores_wall_clock_jumps_and_preserves_existing_test() {
    // Single pass with old wall-clock heartbeat -> 0 warnings (live_engine_with_old_heartbeat_is_not_killed stays green).
    // Unchanged heartbeat across >= 120s monotonic daemon elapsed (after ENGINE_START_GRACE_MS) -> 1 msg_loop_warn_<id>_hb_<hb>.
}

// loops/cli.rs:
#[test]
fn ack_read_notice_and_cmd_watch_ack_warnings_while_loop_is_running() { /* ... */ }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib orch::store::tests::record_loop_warning loops::watch::tests::watch_loops_emits loops::watch::tests::watch_loops_monotonic loops::cli::tests::ack_read_notice_and_cmd_watch`
Expected: FAIL.

- [ ] **Step 3: Implement `orch/store.rs`, `loops/watch.rs`, daemon wiring, and CLI running-run warning ack**

- In `src/orch/store.rs`:
  - `record_loop_warning`: transaction doing `INSERT OR IGNORE INTO runs (id, ..., status) VALUES ('loop_' || run_id, ..., 'active')` then `INSERT OR IGNORE INTO messages (id, run_id, ..., pointer_state, delivery_attempts) VALUES (msg_id, 'loop_' || run_id, ..., 'pending', 0)`.
  - `pending_pointer_targets` (`L1970`): exclude `substr(id, 1, 14) = 'msg_loop_warn_'` from the 30s `LOOP_NOTIFY_GRACE_MS` filter so warnings deliver immediately once `warn_stall_secs` has elapsed.
  - `requeue_expired_pointers_detailed` (`L1931`): exclude `id LIKE 'msg_loop_warn_%'` from the 30s requeue (at most 1 delivery after first send).
  - `ack_loop_warnings`: `UPDATE messages SET pointer_state = 'acknowledged', acknowledged_at_ms = ? WHERE id LIKE 'msg_loop_warn_' || ? || '_%' AND (? IS NULL OR target_terminal = ?) AND pointer_state IN ('pending', 'delivered', 'delivery_stalled')`.
  - Update `record_loop_final` (`UPDATE runs SET status = 'completed' WHERE id = 'loop_' || ?` + call `ack_loop_warnings`) and `mark_loop_undelivered` (also mark pending `msg_loop_warn_<run_id>_%` as `delivery_stalled`).
- In `src/loops/watch.rs`:
  - Load `state.json` once for `RUNNING` runs; when `caller_is_alive_for_delivery` is true:
    - Read effective `warn_stall_secs` (from `frozen.json` with fallback `DEFAULT_WARN_STALL_SECS`).
    - If `active_stage` is `Some` and `warn_stall_secs > 0` and `now_ms - state.last_activity_at_ms >= warn_stall_ms`: call `store.record_loop_warning(...)` with `msg_loop_warn_<run_id>_<started_at_ms>`.
    - Else if `active_stage` is `None` or activity resumed: call `store.ack_loop_warnings(&rec.run_id, None, now_ms)`!
    - Update `HeartbeatStallTracker` with monotonic `Instant` (or injected clock in tests); if unchanged `>= 120s` and `now_ms - state.started_at_ms > ENGINE_START_GRACE_MS`, emit `msg_loop_warn_<run_id>_hb_<heartbeat_at_ms>`.
  - When `!caller_is_alive_for_delivery`: stall any pending `msg_loop_warn_*` for that run.
- In `src/loops/cli.rs`: extend `ack_read_notice` so on `Running` runs from the matching caller terminal it calls `store.ack_loop_warnings(&run_id, Some(&caller), now_ms)`, and call `ack_notice_on_read` in `cmd_watch` and `cmd_inspect`.
- Wire a persistent `HeartbeatStallTracker` in the daemon tick loop where `watch_loops` is called.

- [ ] **Step 4: Run full test suite**

Run: `cargo test --lib orch::store:: loops::watch:: loops::cli:: && cargo test`
Expected: PASS (all existing tests including `live_engine_with_old_heartbeat_is_not_killed` + all new tests green).

- [ ] **Step 5: Commit**

```bash
git add src/orch/store.rs src/loops/watch.rs src/loops/cli.rs src/daemon.rs
git commit -m "feat(loops): add auto-cancelling non-destructive stall warnings in orch.db and daemon watcher"
```

---

## Final Verification Gate (End of All Waves)

- [ ] Run full workspace test suite: `cargo test`
- [ ] Run linter & format check: `cargo clippy --all-targets -- -D warnings && cargo fmt --check`
- [ ] Review full `git diff` against [docs/superpowers/specs/2026-12-15-loop-efficiency-design.md](file:///home/ubuntu/projetos/tchelvis-supervisor/docs/superpowers/specs/2026-12-15-loop-efficiency-design.md) acceptance criteria 1–5.
