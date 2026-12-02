# `tchelvis-tabs` Agent Icon Resolution & Tab Click Switching Fix

Date: 2026-12-02
Status: Approved

## Root Causes

1. **Tab click does nothing (`paneId` resolves to `null`)**: `resolveTabLead` in `assets/herdr-app/mods/tchelvis-tabs/main.js` only reads `tab?.active_pane ?? tab?.panes?.[0]` as a string ID. When Herdr tabs omit `active_pane`/`panes`, store pane objects in `tab.panes`, or link panes via `p.tab`/`p.tab_id`/`p.tab_name`, `agents()` (`space_name` + `tab_name`), or `terminals()` (`where: "<space> / <tab>"`), `paneId` resolves to `null` and `on_click` becomes a silent no-op.
2. **Missing agent icon on custom-named tabs (e.g. `arte-javali` shows `>_`)**: `resolveTabLead` never consults `agents()`, `shared("cockpit.snapshot")`, `term.labels["cockpit.agent"]`, `term.agent`, or `hc attach <addr>` wrapper targets. Tabs only showed an agent glyph if `tab.name` itself contained an agent keyword (e.g. `agy-arte-acabamento-1`).

---

## Changes (`assets/herdr-app/mods/tchelvis-tabs/main.js`, `tests/mod/tabs.test.mjs`)

- Import `agents` and `shared` from `"herdr"`.
- Add pure helpers:
  - `paneIdFrom(v)`: extracts a non-empty string ID from either a string or a pane object (`v?.pane ?? v?.id ?? null`).
  - `extractAttachTarget(term)`: extracts the target address/name when a terminal runs `hc attach <target>` or `herdr-core attach <target>` (via `term.argv`, `term.command`, or `term.title`).
  - `resolveTabLead(tab, allPanes, allTerms, allAgents = [], activeSpace = null, cockpitSnap = null)` (preserving backward compatibility with 3-arg callers):
    1. Resolve `paneId` and `pane` in priority order:
       - Direct on `tab`: `paneIdFrom(tab?.active_pane) ?? paneIdFrom(tab?.pane) ?? paneIdFrom(tab?.panes?.[0])`, matched in `allPanes` via `paneKey(p) === paneId` (or using the inline pane object if `tab.active_pane`/`tab.panes?.[0]` is an object).
       - From `allPanes`: match `p.tab === tab.id || p.tab_id === tab.id` (preferring `p.active`), or active-space match (`!activeSpace?.id || !p.space || p.space === activeSpace.id`) with `p.tab_name === tab.name`.
       - From `allAgents`: match active space (`!activeSpace?.name || !a.space_name || a.space_name === activeSpace.name`) and `(a.tab === tab.id || a.tab_id === tab.id || (tab.name && a.tab_name === tab.name))`; resolve `pane` via `a.pane` in `allPanes` or `p.terminal === a.address` (including `hc attach` wrapper panes).
       - From `allTerms`: match `t.where === "${activeSpace.name} / ${tab.name}"` (when both exist) or `t.name === tab.name`; resolve `pane` via `p.terminal === t.address` (or wrapper pane).
    2. Resolve `term` (and dereference `targetTerm` if `term` is an `hc attach` wrapper), `agent` (from `allAgents` by terminal address, `a.pane`, or space + `tab_name`), and `snapAgent` (from `cockpitSnap?.agents` by address).
    3. Resolve `program` object (preserving `.icon` / `.tint` when present) from `pane?.program ?? agent?.program ?? targetTerm?.program ?? term?.program`.
    4. Resolve `programName` by checking the first candidate with a known agent glyph (or first non-empty name) across:
       `program?.name`, `program?.key`, `typeof agent?.program === "string" ? agent.program : agent?.program?.name`, `agent?.agent`, `targetTerm?.labels?.["cockpit.agent"]`, `term?.labels?.["cockpit.agent"]`, `targetTerm?.agent`, `term?.agent`, `targetTerm?.foreground?.name ?? targetTerm?.foreground`, `term?.foreground?.name ?? term?.foreground`, `snapAgent?.agent_kind`, `pane?.title`, `tab?.name`.
    5. Return `{ paneId, pane, program, programName, agentAddress }`.
  - `focusTabTarget(item, runFn)`:
    - If `item?.paneId` -> `runFn("pane.focus", { pane: item.paneId })`
    - Else if `item?.agentAddress` -> `runFn("agent.focus", { terminal: item.agentAddress })`
    - Else if `item?.tab?.id` -> `runFn("tab.select", { tab: item.tab.id })`
    - Never invoke `"tab.focus"` or `"tab.close"`.
- Update `render()` to read `agents() ?? []` and `shared("cockpit.snapshot")` once and pass them with `activeSpace` into `resolveTabLead`, passing `agentAddress` on each item.
- Update `item(c, i)` to use `focusTabTarget(c, run)` in `on_click` and render `program.icon` -> `knownAgentGlyph(c.programName ?? tab.name)` -> `>_`.
- Add unit tests in `tests/mod/tabs.test.mjs` covering:
  - pane objects in `tab.panes`
  - `p.tab === tab.id`
  - `agents()` match for custom tab names (`arte-javali`)
  - `terminals()` `where` + `cockpit.agent` label + `hc attach` wrapper dereferencing
  - `cockpit.snapshot` `agent_kind` fallback
  - `focusTabTarget` dispatch order (`pane.focus` -> `agent.focus` -> `tab.select`)

---

## Acceptance Criteria

- `cargo test` passes with 0 failures (including `assets::tests` asserting `pane.focus`, `!tab.focus`, `!window.minimize`, `!localStorage`).
- `cargo clippy --all-targets` is clean.
- `node --import ./tests/mod/stub-hooks.mjs --test tests/mod/*.test.mjs` passes with 0 failures.
