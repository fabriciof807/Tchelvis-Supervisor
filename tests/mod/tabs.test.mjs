import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import TchelvisTabsMod, {
  paneKey,
  knownAgentGlyph,
  resolveTabLead,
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
