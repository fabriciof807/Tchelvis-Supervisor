import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../..");
const mainJsPath = path.join(repoRoot, "assets/herdr-app/mods/tchelvis/main.js");

test("Inspector Output Preview and formatTerminalPreviewLines are removed from main.js", () => {
  const src = fs.readFileSync(mainJsPath, "utf8");
  assert.equal(src.includes("TERMINAL · LAST 40 LINES"), false);
  assert.equal(src.includes("OUTPUT PREVIEW"), false);
  assert.equal(src.includes("formatTerminalPreviewLines"), false);
});
