# Herdr UI Polish, Inspector Cleanup, Log Clear & Overlay Dismissal

Date: 2026-12-01
Status: Approved

## Objective

Fix four Herdr desktop mod & supervisor UX issues:
1. Fix the `tchelvis-tabs` mod runtime crash and align its visual styling with the target tab bar layout.
2. Remove the unused `TERMINAL · LAST 40 LINES` / Output Preview section and its `hc read` polling from the Inspector panel.
3. Add a `Limpar` button in the Supervisor Log panel backed by `tchelvis supervisor log --clear`.
4. Dismiss cross-panel overlays (`Supervisor model`, `Usage`) and stale notices (`this.note`) when switching panels (e.g. switching to `Chat`).

---

## 1. `tchelvis-tabs` Crash Fix & Styling (`assets/herdr-app/mods/tchelvis-tabs/main.js`)

- Fix invalid `gpui-kit` color/theme/method usages causing runtime errors:
  - Replace `"transparent"` with `"#00000000"`.
  - Replace `t.fg` with `t.foreground` and `t.bg` with `t.background`.
  - Replace `.border_1()` with `.border(1)` and `.border_b_1()` with `.border_b(1)`.
- Align tab bar appearance:
  - Fallback `>_` glyph when a tab's lead pane has no program icon.
  - Active tab rendered as a pill (`t.surface` background, `t.border` border) with the `×` close button.
  - Inactive tabs rendered cleanly without border/background or `×` close button.
  - Move `+` (`tab-new`) button to the right-side actions container immediately before `Files` / `Changes` ghost buttons.
  - Keep mutual exclusion: opening `panel` (`Files` / `Changes`) hides `tchelvis-inspector`.
- Tests: update `tests/mod/stub-hooks.mjs` (`openOverlay`, `ScrollHandle`) and add `tests/mod/tabs.test.mjs`.

---

## 2. Remove Inspector Output Preview (`assets/herdr-app/mods/tchelvis/main.js`)

- Remove `formatTerminalPreviewLines`, `this.screenCache`, `this._lastScreenText`, and the `hc(["read", addr, "--lines", "60"])` polling block from `refreshInspector(cx)` (preserving `tchelvis inspect <addr> --json`).
- Remove the `TERMINAL · LAST 40 LINES` / `OUTPUT PREVIEW · LAST 25 LINES · SANITIZED` section and its helper variables from `renderInspector(cx)`.
- Update `tests/mod/icons.test.mjs` and `tests/mod/preview.test.mjs` accordingly.

---

## 3. Clear Supervisor Log (`src/supervisor/events.rs`, `src/supervisor/mod.rs`, `src/main.rs`, `assets/herdr-app/mods/tchelvis/main.js`)

- Backend:
  - `clear_events(path: &Path) -> Result<()>` in `src/supervisor/events.rs` removes both `supervisor_events.jsonl` and its rotated `.1` file (ignoring `NotFound`).
  - `clear_supervisor_log()` and `clear_supervisor_log_from(state_file_path: &Path)` in `src/supervisor/mod.rs`.
  - `--clear` flag on `tchelvis supervisor log` in `src/main.rs` (prints `{"cleared":true}` with `--json` or `Log do supervisor limpo.`).
- Mod UI:
  - `this.logClearing` state and `clearSupervisorLog(cx)` calling `exec("tchelvis", ["supervisor", "log", "--clear", "--json"], { timeout: 8000 })`.
  - `Limpar` button (`id: "ck-log-clear"`) aligned right in `renderLogBody` filter bar, disabled when `events.length === 0 || this.logClearing`.
- Tests: unit tests in `src/supervisor/events.rs` and `tests/mod/log-view.test.mjs`.

---

## 4. Dismiss Cross-Panel Overlays & Notices (`assets/herdr-app/mods/tchelvis/main.js`)

- Add `dismissPanelOverlays(clearNote = false)` on `TchelvisMod` to close `usageOpen`, `usageOnlyDrawer`, `usageMenuOpen`, `modelPickerOpen`, `modelPickerOnlyDrawer`, `modelListShowAll`, `modelDeletePending`, `fallbackModelsOpen`, clear corresponding `shared("cockpit.*")` keys, blur `"fallbackHost"` / `"modelFilter"` editing fields, and optionally clear `this.note`.
- Invoke `this.dismissPanelOverlays(true)` in `openDrawerView`, `selectLogAgent`, and `ck-ins-close`.
- Clear `this.note = ""` when opening `toggleUsagePopup` or `toggleModelPicker`.
- Tests: add `tests/mod/panel-switch.test.mjs`.

---

## Acceptance Criteria

- `cargo test` passes with 0 failures.
- `cargo clippy --all-targets` is clean.
- `/home/ubuntu/.local/share/mise/installs/node/lts/bin/node --import ./tests/mod/stub-hooks.mjs --test tests/mod/*.test.mjs` passes with 0 failures.
