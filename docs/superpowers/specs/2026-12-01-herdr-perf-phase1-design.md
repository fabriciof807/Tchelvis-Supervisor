# Phase 1: Herdr Performance Optimization (Daemon Rust + Mod JS)

Date: 2026-12-01
Status: Approved

## Objective

Eliminate `herdr-core` freezes, excessive disk writes (`docs.json` / `shared.json`), startup/polling subprocess storms, and unnecessary QuickJS re-renders — **without altering visual styling, layout proportions, or existing features** (preserving `loop_progress` / `loopProgressTitle` intact).

## Non-goals (Phase 2)

- Visual changes, typography (`11.5`/`12`, `t.dim` → `t.muted`), `ghostBtn`, `layout` icon, and proportions in `tchelvis.json`.
- On-demand Inspector opening, `"hidden": true` on startup, and `tchelvis-tabs` mod.
- New Output Preview using `hc read`.

---

## Part A — Daemon Rust (`src/herdr.rs`, `src/daemon.rs`, `src/correlate.rs`)

1. **Ignore `doc` events in `FleetTracker::apply_stream_item` (`src/herdr.rs`)**
   - Return `false` for `doc` events without a terminal (the daemon does not consume third-party docs such as `herdr-app`, so treating them as fleet changes triggers unnecessary `run_orch_cycle` + `materialize_snapshot` + `doc.get` cycles).
2. **Deterministic fallback for `updated_at` (`src/correlate.rs`)**
   - In `build_initial_agent_row`, use `0` instead of `now_sec` when `status_ms`, `finished_ms`, and `created_ms` are all absent, so `doc_needs_publish` does not see a per-second diff.
3. **In-memory cache for `publish_doc_snapshot` (`src/herdr.rs`, `src/daemon.rs`)**
   - Keep `publish_doc_snapshot` signature intact; add `publish_doc_snapshot_cached` using `last_published_doc: Option<Value>`.
   - Skip both `doc.get` and `doc.set` RPCs when `!doc_needs_publish(prev, &val)`.
   - Clear `last_published_doc` when `*rpc = None`, on RPC error, or when `herdr_connected` becomes `false`.
4. **Reuse `OrchStore` in `materialize_snapshot` (`src/daemon.rs`)**
   - Keep `pub async fn materialize_snapshot` signature unchanged for callers/tests.
   - Extract `materialize_snapshot_with_orch(..., orch: Option<&OrchStore>)` and pass `ctx.orch_store` in `refresh_and_publish_snapshot` and initial `run_daemon` snapshot so SQLite is not reopened on every event or 5s tick.
5. **Move `worktree_tick` synchronous filesystem reads off the async executor (`src/daemon.rs`)**
   - Increase `worktree_tick` interval from `2s` to `5s` and run `resolve_git_head_file` + `fs::read_to_string` inside `tokio::task::spawn_blocking`.

---

## Part B — Mod JS (`assets/herdr-app/mods/tchelvis/main.js`)

1. **Pure `render()` — no side effects during render**
   - `selectedAddress()`: remove `setShared("cockpit.lastFocusedTerminal")` and `setShared("cockpit.selected")` from inside `selectedAddress()`; sync focus outside `render()` via `syncFocusedSelection()` using `setSharedIfChanged`.
   - `renderFleet()`: guard `setAgentOrder(orderedAddrs)` so it only fires when the address sequence changes.
2. **`setSharedIfChanged` + conditional `cx.notify()` + stdout caching**
   - Export `setSharedIfChanged(key, value)` comparing serialized JSON before calling `setShared`.
   - Use it for `cockpit.snapshot`, `supervisor.snapshot`, `supervisor.lastError`, `supervisor.evaluating`, `supervisor.forceEvaluating`, `cockpit.home`, `cockpit.selected`, `cockpit.lastFocusedTerminal`.
   - Cache stdout strings (`_lastCockpitStdout`, `_lastSupervisorStdout`, `_lastHomeStdout`, `_lastLogStdout`, `_lastInspectStdout[addr]`) and skip `JSON.parse`, `setShared`, and `cx.notify()` when unchanged.
   - `tickSupervisor(cx, force)`: only set `supervisor.evaluating` when `force === true`.
3. **Visibility helpers, longer intervals, and clean startup**
   - Add `windowHidden()` and `nodeHidden(id)`.
   - Intervals & visibility guards:
     - `refreshCockpit`: `15s` (skip if `windowHidden()`).
     - `tickSupervisor`: `30s` (skip if `windowHidden()`).
     - `fetchHomeSnapshot`: `20s` (skip if `windowHidden() || nodeHidden("tchelvis-home")`; skip initial mount fetch if hidden or `shared("cockpit.home")` exists).
     - `refreshInspector`: `15s` (skip if `windowHidden() || nodeHidden("tchelvis-inspector")`).
     - `fetchSupervisorLog`: `15s` (skip if `windowHidden() || nodeHidden("tchelvis-inspector")` or viewMode !== `"log"`).
     - `fetchUsageSnapshot`: `60s` (skip if `windowHidden() || nodeHidden("tchelvis-inspector")` or `!shared("cockpit.usageOpen")`).
     - `bench` timer (`1s`): skip if `!this.benchRunning || windowHidden() || nodeHidden("tchelvis-inspector")`.
     - Inspector mount: if `nodeHidden("tchelvis-inspector")`, defer `inspect`/`usage`/`doctor`/`bench` until opened; remove redundant `fetchHomeSnapshot` on inspector mount if `shared("cockpit.home")` exists.
4. **Memoize `mergeFleetRows`**
   - Keep `export function mergeFleetRows(...)` pure and exported; add a memoized wrapper used across the mod's render/action call sites.
5. **Limit Inspector Log fetch**
   - Reduce `fetchSupervisorLog` from `--limit 200` to `--limit 50`.

---

## Acceptance Criteria

- `cargo test` passes (including unit tests for `apply_stream_item` ignoring `doc` events, `updated_at == 0` fallback, and cached `publish_doc_snapshot`).
- `cargo clippy --all-targets` is clean.
- `node --test tests/mod/*.test.mjs` passes (including `tests/mod/perf.test.mjs` for `setSharedIfChanged`, pure `selectedAddress`, memoized `mergeFleetRows`, and preserved `loopProgressTitle`).
