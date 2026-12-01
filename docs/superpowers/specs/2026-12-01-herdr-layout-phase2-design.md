# Phase 2: Herdr Layout, `tchelvis-tabs`, Typography, On-Demand Inspector & Output Preview

Date: 2026-12-01
Status: Approved

## Objective

Apply the UX, readability, layout sizing, on-demand Inspector, dedicated `tchelvis-tabs` mod, and real terminal Output Preview improvements from `tchelvis-clean` on top of Phase 1's performance optimizations — while preserving `loop_progress` / `loopProgressTitle` intact.

---

## Part A — Layout, Icon & Packaging (`assets/herdr-app/`, `src/assets.rs`, `src/setup.rs`)

1. **Layout proportions and startup state (`assets/herdr-app/layouts/tchelvis.json`)**
   - `tchelvis-pill`: `size.px` `36` → `40`
   - `tchelvis-inspector`: `size.px` `420` → `340`, `min` `310` → `280`, `"hidden": true` on startup
   - `status`: `size.px` `28` → `30`
   - `tabs`: `content.mod` `"tabs"` → `"tchelvis-tabs"`
2. **Missing `layout` icon (`assets/herdr-app/mods/tchelvis/icons/layout-panel-left.svg`)**
   - Add Lucide `layout-panel-left.svg`, register in `HERDR_MOD_ICONS` (`src/assets.rs`, 17 → 18 icons), and register `layout: "layout-panel-left"` in `ICONS` (`main.js`).
3. **Dedicated `tchelvis-tabs` mod (`assets/herdr-app/mods/tchelvis-tabs/`)**
   - Based on `tabs-clean/main.js`, without restoring/closing the side panel on space switch and without `localStorage.setItem("panels", ...)` writes in `render()`.
   - Opening `panel` (Files/Changes) hides `tchelvis-inspector` first so both right panels are never open together.
   - Packaged in `src/assets.rs` (`HERDR_TABS_MOD_MAIN_JS`, `HERDR_TABS_MOD_JSON`) and installed/verified/uninstalled by `src/setup.rs` under the `herdr-mod` target.

---

## Part B — Mod `tchelvis` (`assets/herdr-app/mods/tchelvis/main.js`, `tests/mod/`)

1. **On-demand Inspector & mutual exclusion with `panel`**
   - Fleet card `on_click` focuses/attaches the terminal (`focusOrAttachTerminal`) and calls `refreshInspector(cx)` only if `!nodeHidden("tchelvis-inspector")` — never calls `layout.toggle`.
   - Opening the Inspector (top bar, `openDrawerView`, `toggleUsagePopup`, `toggleModelPicker`, `selectLogAgent`) hides `panel` first if `!nodeHidden("panel")`.
2. **Top bar cleanup & typography/contrast pass**
   - `ghostBtn(t, id, label, onClick)` for secondary actions (`Poll Now`, `Load/Unload LLM`, `Switch Layout`).
   - `ck-pill-layout` renders `icon("layout", 13, t.muted) ?? "Layout"`.
   - View switcher tabs (`Home`, `Inspector`, `Doctor`, `Chat`, `Log`) show icon-only when inactive and icon + label when active.
   - Minimum readable font size raised from `10`/`10.5`/`11` to `11.5`/`12`; readable `t.dim` labels/metadata upgraded to `t.muted`.
3. **Output Preview via `hc read`**
   - `refreshInspector(cx)` (when `!windowHidden() && !nodeHidden("tchelvis-inspector")` and on the `"inspector"` tab) reads `hc(["read", addr, "--lines", "60"])` into `this.screenCache[addr]`, falling back cleanly to `last_output_preview` if unavailable.
   - Exported `formatTerminalPreviewLines(rawText, maxLines = 40)` preserves indentation and table borders, trims trailing whitespace, collapses blank lines, caps at 40 lines, and converts spaces to `\u00A0`.
   - Rendered with `settings()?.font_family ?? "JetBrains Mono"`, `11.5px`, `line-height 17px`, `whitespace_nowrap`, and `overflow_x_scrollbar`, with dynamic section header (`TERMINAL · LAST 40 LINES` vs `OUTPUT PREVIEW · LAST 25 LINES · SANITIZED`).

---

## Acceptance Criteria

- `cargo test` passes (including `assets::tests` for layout schema/18 icons/`tchelvis-tabs` and `setup::tests`).
- `cargo clippy --all-targets` is clean.
- `node --import ./tests/mod/stub-hooks.mjs --test tests/mod/*.test.mjs` passes (including `tests/mod/preview.test.mjs`, `icons.test.mjs`, `log-view.test.mjs`, and `perf.test.mjs`).
