import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import TchelvisTabsMod from "../../assets/herdr-app/mods/tchelvis-tabs/main.js";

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
});

test("TchelvisTabsMod render(), item(), and panelButton() succeed without throwing", () => {
  const mod = new TchelvisTabsMod();
  mod.init();

  assert.doesNotThrow(() => mod.render());
  assert.doesNotThrow(() =>
    mod.item({ tab: { id: "t1", active: true, named: true, name: "Shell" }, lead: null }, 0)
  );
  assert.doesNotThrow(() =>
    mod.item(
      {
        tab: { id: "t2", active: false, named: false },
        lead: { program: { name: "Claude", icon: "claude.svg", agent: true }, title: "Work" },
      },
      1
    )
  );
  assert.doesNotThrow(() =>
    mod.item(
      {
        tab: { id: "t3", active: false, named: false },
        lead: { program: { name: "App", icon: "app.png" }, title: "App" },
      },
      2
    )
  );
  assert.doesNotThrow(() => mod.panelButton("files", "Files"));
  assert.doesNotThrow(() => mod.panelButton("changes", "Changes", "mods/tchelvis/icons/diff.svg"));
});
