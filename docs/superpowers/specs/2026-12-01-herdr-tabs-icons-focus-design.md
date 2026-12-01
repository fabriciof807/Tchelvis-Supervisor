# `tchelvis-tabs` Agent Icons, `pane.focus`, and Window Button Removal

Date: 2026-12-01
Status: Approved

## Root Causes

1. **Missing agent icon**: `render()` in `assets/herdr-app/mods/tchelvis-tabs/main.js` indexed panes by `p.id`, whereas Herdr pane objects identify themselves via `p.pane ?? p.id`, and program metadata may live on the `terminals()` entry (`address === pane.terminal`, via `program` or `foreground.name`). Because `lead` resolved to `null`, tabs showed no agent icon.
2. **`tab.focus failed: unknown command`**: Clicking a tab invoked `run("tab.focus", { tab: tab.id })`, which is not a valid `herdr-app` command. Switching to a pane uses `run("pane.focus", { pane: c.paneId })`. Likewise, `tab.close` is unverified and is removed along with the `×` close button to avoid the same error toast.
3. **Unwanted window buttons**: The `winBtn` block (`window.minimize`, `window.maximize`, `window.close`) next to `Changes` is unnecessary and should be removed.

---

## Changes (`assets/herdr-app/mods/tchelvis-tabs/main.js`, `tests/mod/tabs.test.mjs`)

- Import `terminals` from `"herdr"`.
- Export pure helpers:
  - `paneKey(p)` returning `p?.pane ?? p?.id ?? null`.
  - `knownAgentGlyph(name)` mapping `claude` → `"✦"`, `codex` → `"◎"`, `pi` → `"π"`, `opencode` → `"</>"`, `antigravity`/`agy` → `"✧"`, otherwise `null`.
  - `resolveTabLead(tab, allPanes, allTerms)` resolving `{ paneId, pane, program, programName }` across `tab.active_pane ?? tab.panes?.[0]`, `paneKey(p)`, and `terminals()` (`program` string/object or `foreground.name`).
- In `render()` and `item(c, i)`:
  - Render icon in priority order: `program.icon` (`.svg` or `program.tint` via `svg()`, else `image()`), `knownAgentGlyph(programName ?? tab.name)`, then `>_` fallback.
  - On tab click, run `pane.focus` with `{ pane: c.paneId }` when `c.paneId` is present; remove `"tab.focus"`, `"tab.close"`, and `tab-close-*`.
  - Remove `winBtn`, `showWinButtons`, and the window buttons block while keeping `lightsPadding`.
- Update `tests/mod/tabs.test.mjs` with source assertions and unit tests for `paneKey`, `knownAgentGlyph`, and `resolveTabLead`.
- Update `src/assets.rs` (`test_embedded_layout_json_is_valid_and_matches_schema`) to assert `pane.focus`, `!tab.focus`, and `!window.minimize` instead of the removed `mods/tabs/win-*.svg` icons.

---

## Acceptance Criteria

- `cargo test` passes with 0 failures.
- `cargo clippy --all-targets` is clean.
- `node --import ./tests/mod/stub-hooks.mjs --test tests/mod/*.test.mjs` passes with 0 failures.
