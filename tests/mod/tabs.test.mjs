import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import TchelvisTabsMod, {
  paneKey,
  paneIdFrom,
  extractAttachTarget,
  knownAgentGlyph,
  resolveTabLead,
  focusTabTarget,
} from "../../assets/herdr-app/mods/tchelvis-tabs/main.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../..");
const mainJsPath = path.join(repoRoot, "assets/herdr-app/mods/tchelvis-tabs/main.js");

test("tchelvis-tabs/main.js uses valid GPUI tokens and border methods", () => {
  const src = fs.readFileSync(mainJsPath, "utf8");
  assert.doesNotMatch(src, /"transparent"/);
  assert.doesNotMatch(src, /\bt\.fg\b/);
  assert.doesNotMatch(src, /\bt\.bg\b/);
  assert.doesNotMatch(src, /\.border_1\(/);
  assert.doesNotMatch(src, /\.border_b_1\(/);
  assert.doesNotMatch(src, /"tab\.focus"/);
  assert.doesNotMatch(src, /"tab\.close"/);
  assert.doesNotMatch(src, /window\.minimize/);
  assert.doesNotMatch(src, /window\.maximize/);
  assert.doesNotMatch(src, /window\.close/);
  assert.doesNotMatch(src, /\bwinBtn\b/);
});

test("TchelvisTabsMod render(), item(), and panelButton() succeed without throwing", () => {
  const mod = new TchelvisTabsMod();
  mod.init();

  assert.doesNotThrow(() => mod.render());
  assert.doesNotThrow(() =>
    mod.item({ tab: { id: "t1", active: true, named: true, name: "Shell" }, lead: null, paneId: "p1", programName: null }, 0)
  );
  assert.doesNotThrow(() =>
    mod.item(
      {
        tab: { id: "t2", active: false, named: false },
        lead: { program: { name: "Claude", icon: "claude.svg", agent: true }, title: "Work" },
        paneId: "p2",
        programName: "Claude",
      },
      1
    )
  );
  assert.doesNotThrow(() =>
    mod.item(
      {
        tab: { id: "t3", active: false, named: false },
        lead: { program: { name: "App", icon: "app.png" }, title: "App" },
        paneId: "p3",
        programName: "App",
      },
      2
    )
  );
  assert.doesNotThrow(() => mod.panelButton("files", "Files"));
  assert.doesNotThrow(() => mod.panelButton("changes", "Changes", "mods/tchelvis/icons/diff.svg"));
});

test("paneKey extracts pane or id", () => {
  assert.equal(paneKey({ pane: "p1" }), "p1");
  assert.equal(paneKey({ id: "p2" }), "p2");
});

test("resolveTabLead resolves pane, terminal program, and fallbacks", () => {
  const panes = [{ pane: "p1", terminal: "t1" }];
  const terms = [{ address: "t1", program: { name: "Claude", icon: "claude.svg", agent: true } }];
  const resolved = resolveTabLead({ active_pane: "p1" }, panes, terms);
  assert.equal(resolved.paneId, "p1");
  assert.equal(resolved.program?.icon, "claude.svg");
  assert.equal(resolved.programName, "Claude");

  const fallback = resolveTabLead(
    { panes: ["p2"] },
    [{ id: "p2", terminal: "t2" }],
    [{ address: "t2", foreground: { name: "codex" } }]
  );
  assert.equal(fallback.paneId, "p2");
  assert.equal(fallback.program, null);
  assert.equal(fallback.programName, "codex");
});

test("knownAgentGlyph maps known agents and returns null otherwise", () => {
  assert.equal(knownAgentGlyph("claude"), "✦");
  assert.equal(knownAgentGlyph("bash"), null);
});

test("paneIdFrom extracts non-empty string ID from string or pane object", () => {
  assert.equal(paneIdFrom("p1"), "p1");
  assert.equal(paneIdFrom(""), null);
  assert.equal(paneIdFrom("   "), null);
  assert.equal(paneIdFrom({ pane: "p2" }), "p2");
  assert.equal(paneIdFrom({ id: "p3" }), "p3");
  assert.equal(paneIdFrom({ pane: "" }), null);
  assert.equal(paneIdFrom(null), null);
});

test("extractAttachTarget parses hc attach and herdr-core attach from argv, command, and title", () => {
  assert.equal(extractAttachTarget({ argv: ["hc", "attach", "t11g"] }), "t11g");
  assert.equal(
    extractAttachTarget({ argv: ["/usr/local/bin/herdr-core", "attach", "--readonly", "arte-javali"] }),
    "arte-javali"
  );
  assert.equal(extractAttachTarget({ command: "hc attach main/t9a" }), "main/t9a");
  assert.equal(extractAttachTarget({ title: "herdr-core attach t42b" }), "t42b");
  assert.equal(extractAttachTarget({ argv: ["sh", "-c", "hc attach t77x"] }), "t77x");
  assert.equal(extractAttachTarget({ argv: ["claude", "--resume"] }), null);
  assert.equal(extractAttachTarget({ title: "attach notes" }), null);
  assert.equal(extractAttachTarget(null), null);
});

test("resolveTabLead handles pane objects in tab.panes", () => {
  const resolved = resolveTabLead(
    { id: "tab1", name: "work", panes: [{ id: "p-inline", terminal: "t1" }] },
    [],
    [{ address: "t1", program: { name: "Claude", icon: "claude.svg", agent: true } }]
  );
  assert.equal(resolved.paneId, "p-inline");
  assert.equal(resolved.pane?.id, "p-inline");
  assert.equal(resolved.program?.icon, "claude.svg");
  assert.equal(resolved.programName, "Claude");
  assert.equal(resolved.agentAddress, "t1");

  const matchedInAllPanes = resolveTabLead(
    { id: "tab2", panes: [{ pane: "p-obj" }] },
    [{ pane: "p-obj", terminal: "t2" }],
    [{ address: "t2", agent: "codex" }]
  );
  assert.equal(matchedInAllPanes.paneId, "p-obj");
  assert.equal(matchedInAllPanes.programName, "codex");
  assert.equal(matchedInAllPanes.agentAddress, "t2");
});

test("resolveTabLead resolves pane via p.tab === tab.id (preferring active pane)", () => {
  const resolved = resolveTabLead(
    { id: "tab-a", name: "dev" },
    [
      { pane: "p-idle", tab: "tab-a", terminal: "t1", active: false },
      { pane: "p-active", tab: "tab-a", terminal: "t2", active: true },
    ],
    [{ address: "t2", foreground: "opencode" }]
  );
  assert.equal(resolved.paneId, "p-active");
  assert.equal(resolved.programName, "opencode");
});

test("resolveTabLead matches agents() for custom tab names like arte-javali", () => {
  const resolved = resolveTabLead(
    { id: "tab-custom", named: true, name: "arte-javali" },
    [{ pane: "p-javali", terminal: "t-javali", program: { name: "zsh" } }],
    [{ address: "t-javali", foreground: { name: "zsh" } }],
    [
      {
        address: "t-javali",
        space_name: "Supervisor",
        tab_name: "arte-javali",
        agent: "antigravity",
      },
    ],
    { id: "sp1", name: "Supervisor" }
  );
  assert.equal(resolved.paneId, "p-javali");
  assert.equal(resolved.programName, "antigravity");
  assert.equal(knownAgentGlyph(resolved.programName), "✧");
  assert.equal(resolved.agentAddress, "t-javali");
});

test("resolveTabLead matches agents() without a pane and falls back to agentAddress", () => {
  const resolved = resolveTabLead(
    { id: "tab-bg", named: true, name: "arte-javali" },
    [],
    [],
    [
      {
        address: "t-bg",
        space_name: "Other",
        tab_name: "arte-javali",
        agent: "claude",
      },
      {
        address: "t-active",
        space_name: "Supervisor",
        tab_name: "arte-javali",
        agent: "codex",
      },
    ],
    { id: "sp1", name: "Supervisor" }
  );
  assert.equal(resolved.paneId, null);
  assert.equal(resolved.programName, "codex");
  assert.equal(resolved.agentAddress, "t-active");
});

test("resolveTabLead resolves terminals() where + cockpit.agent label + hc attach wrapper dereferencing", () => {
  const resolved = resolveTabLead(
    { id: "tab-wrap", named: true, name: "arte-javali" },
    [{ pane: "p-wrap", terminal: "t-wrap", program: { name: "hc" } }],
    [
      { address: "t-wrap", argv: ["hc", "attach", "t-real"] },
      {
        address: "t-real",
        where: "Supervisor / arte-javali",
        labels: { "cockpit.agent": "claude" },
      },
    ],
    [],
    { id: "sp1", name: "Supervisor" }
  );
  assert.equal(resolved.paneId, "p-wrap");
  assert.equal(resolved.programName, "claude");
  assert.equal(knownAgentGlyph(resolved.programName), "✦");
  assert.equal(resolved.agentAddress, "t-real");
});

test("resolveTabLead falls back to cockpit.snapshot agent_kind", () => {
  const resolved = resolveTabLead(
    { id: "tab-snap", active_pane: "p-snap", named: true, name: "arte-javali" },
    [{ pane: "p-snap", terminal: "t-snap", program: { name: "bash" } }],
    [{ address: "t-snap", foreground: { name: "bash" } }],
    [],
    { id: "sp1", name: "Supervisor" },
    { agents: [{ address: "t-snap", agent_kind: "opencode" }] }
  );
  assert.equal(resolved.paneId, "p-snap");
  assert.equal(resolved.programName, "opencode");
  assert.equal(knownAgentGlyph(resolved.programName), "</>");
});

test("focusTabTarget dispatches pane.focus -> agent.focus -> tab.select and never tab.focus/tab.close", () => {
  const calls = [];
  const rec = (cmd, args) => calls.push([cmd, args]);

  focusTabTarget({ paneId: "p1", agentAddress: "t1", tab: { id: "tab1" } }, rec);
  focusTabTarget({ paneId: null, agentAddress: "t2", tab: { id: "tab2" } }, rec);
  focusTabTarget({ paneId: null, agentAddress: null, tab: { id: "tab3" } }, rec);
  focusTabTarget({ paneId: null, agentAddress: null, tab: {} }, rec);

  assert.deepEqual(calls, [
    ["pane.focus", { pane: "p1" }],
    ["agent.focus", { terminal: "t2" }],
    ["tab.select", { tab: "tab3" }],
  ]);
});
