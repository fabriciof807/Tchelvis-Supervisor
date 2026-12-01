import { test } from "node:test";
import assert from "node:assert/strict";
import CockpitMod, {
  setSharedIfChanged,
  createMemoizedMergeFleetRows,
  loopProgressTitle,
} from "../../assets/herdr-app/mods/tchelvis/main.js";

test("setSharedIfChanged skips identical values and writes changed values", () => {
  const key = "test.perf.sharedKey";
  assert.equal(setSharedIfChanged(key, { a: 1, list: [2, 3] }), true);
  assert.equal(setSharedIfChanged(key, { a: 1, list: [2, 3] }), false);
  assert.equal(setSharedIfChanged(key, { a: 1, list: [2, 4] }), true);
  assert.equal(setSharedIfChanged(key, { a: 1, list: [2, 4] }), false);
});

test("selectedAddress is read-only and does not call setShared", () => {
  const src = CockpitMod.prototype.selectedAddress.toString();
  assert.equal(src.includes("setShared("), false);
  assert.equal(src.includes("setSharedIfChanged("), false);
  const inst = Object.create(CockpitMod.prototype);
  assert.equal(inst.selectedAddress(), null);
});

test("createMemoizedMergeFleetRows caches identical inputs and recomputes on changes including loop_progress", () => {
  let currentPanes = [{ pane: "p1", terminal: "term-1", branch: "main", cwd: "/repo" }];
  const memoMerge = createMemoizedMergeFleetRows(() => currentPanes);

  const makeLive = () => [{ address: "term-1", status: "working", program: "claude" }];
  const makeTerms = () => [{ address: "term-1", name: "repo", program: "claude", state: "live" }];
  const makeSnap = (cycle = 1) => ({
    generated_at: "2026-12-01T00:00:00Z",
    agents: [
      {
        address: "term-1",
        name: "repo",
        loop_progress: {
          status: "RUNNING",
          cycle,
          max_cycles: 5,
          role: "coder",
          provider: "codex",
        },
      },
    ],
  });
  const makeSup = () => ({ published_at: 100, agents: [] });

  const first = memoMerge(makeLive(), makeTerms(), makeSnap(1), makeSup());
  const second = memoMerge(makeLive(), makeTerms(), makeSnap(1), makeSup());
  assert.equal(first, second);
  assert.equal(first.length, 1);
  assert.equal(first[0].loop_progress.cycle, 1);

  const third = memoMerge(makeLive(), makeTerms(), makeSnap(2), makeSup());
  assert.notEqual(third, first);
  assert.equal(third[0].loop_progress.cycle, 2);

  currentPanes = [{ pane: "p1", terminal: "term-1", branch: "feat/perf", cwd: "/repo" }];
  const fourth = memoMerge(makeLive(), makeTerms(), makeSnap(2), makeSup());
  assert.notEqual(fourth, third);

  const fifth = memoMerge(makeLive(), makeTerms(), makeSnap(2), {
    published_at: 101,
    agents: [{ agent_id: "term-1", action_card: { reason_for_operator: "approve?" } }],
  });
  assert.notEqual(fifth, fourth);
  assert.equal(fifth[0].status, "blocked");
});

test("loopProgressTitle preserves running and non-running formatting", () => {
  assert.equal(
    loopProgressTitle({
      status: "RUNNING",
      cycle: 2,
      max_cycles: 5,
      role: "coder",
      provider: "codex",
    }),
    "coder: codex · 2/5"
  );
  assert.equal(
    loopProgressTitle({ status: "PAUSED", cycle: 2, max_cycles: 5 }),
    "PAUSED · 2/5"
  );
});
