import test from "node:test";
import assert from "node:assert/strict";

import {
  formatTerminalPreviewLines,
  iconPath,
} from "../../assets/herdr-app/mods/tchelvis/main.js";

test("formatTerminalPreviewLines preserves indentation, table borders, and converts spaces to NBSP", () => {
  const input = [
    "  ┌───────┬───────┐",
    "  │ col A │ col B │   ",
    "  └───────┴───────┘",
  ].join("\n");
  assert.deepEqual(formatTerminalPreviewLines(input), [
    "\u00A0\u00A0┌───────┬───────┐",
    "\u00A0\u00A0│\u00A0col\u00A0A\u00A0│\u00A0col\u00A0B\u00A0│",
    "\u00A0\u00A0└───────┴───────┘",
  ]);
});

test("formatTerminalPreviewLines strips leading/trailing blanks and collapses consecutive blank lines", () => {
  const input = "\n   \n\nfirst\n\n\n\nsecond\n  \n\n";
  assert.deepEqual(formatTerminalPreviewLines(input), [
    "first",
    "",
    "second",
  ]);
});

test("formatTerminalPreviewLines handles CRLF and caps at 40 lines by default", () => {
  const lines = Array.from({ length: 55 }, (_, i) => `line ${i + 1}`);
  const out = formatTerminalPreviewLines(lines.join("\r\n"));
  assert.equal(out.length, 40);
  assert.equal(out[0], "line\u00A016");
  assert.equal(out[39], "line\u00A055");
});

test("formatTerminalPreviewLines handles empty, whitespace-only, null, and undefined", () => {
  assert.deepEqual(formatTerminalPreviewLines(""), []);
  assert.deepEqual(formatTerminalPreviewLines("   \n\t \n"), []);
  assert.deepEqual(formatTerminalPreviewLines("   \n  \n"), []);
  assert.deepEqual(formatTerminalPreviewLines(null), []);
  assert.deepEqual(formatTerminalPreviewLines(undefined), []);
});

test('iconPath("layout") resolves to layout-panel-left.svg', () => {
  assert.equal(
    iconPath("layout"),
    "mods/tchelvis/icons/layout-panel-left.svg"
  );
});
