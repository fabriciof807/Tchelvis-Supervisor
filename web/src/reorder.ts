import type { StageDef, WorkflowStepDef } from './types';

const GENERIC_STAGE_RE = /^(stage|gate)-(\d+)$/;
const GENERIC_STEP_RE = /^step-(\d+)$/;

/**
 * Reorders stages in a Loop, automatically:
 * 1. Renumbering generic `stage-N` / `gate-N` IDs to reflect their new 1-based position
 *    (while leaving custom semantic IDs like `plan`, `implement`, `review` untouched).
 * 2. Remapping all transition references (`next`, `on_pass`, `on_retry`, `on_fail`)
 *    whenever an ID was renumbered.
 * 3. Re-wiring sequential forward transitions (`next` / `on_pass`) to follow the new
 *    linear stage order (and pointing the last stage to `done`).
 */
export function reorderLoopStages(
  stages: StageDef[],
  fromIdx: number,
  toIdx: number,
): StageDef[] {
  if (
    fromIdx === toIdx ||
    fromIdx < 0 ||
    toIdx < 0 ||
    fromIdx >= stages.length ||
    toIdx >= stages.length
  ) {
    return stages;
  }

  const reordered = stages.map((s) => ({
    ...s,
    reads: [...s.reads],
    checks: [...s.checks],
  }));
  const [moved] = reordered.splice(fromIdx, 1);
  reordered.splice(toIdx, 0, moved);

  // Collect custom (non-generic) IDs so auto-renumbering never collides with them
  const reserved = new Set<string>();
  for (const st of reordered) {
    if (!GENERIC_STAGE_RE.test(st.id)) {
      reserved.add(st.id);
    }
  }

  // Build oldId -> newId map for generic stage-N / gate-N IDs
  const idMap = new Map<string, string>();
  const usedNewIds = new Set<string>(reserved);

  reordered.forEach((st, idx) => {
    const match = GENERIC_STAGE_RE.exec(st.id);
    if (!match) return;
    const prefix = match[1];
    let candidateNum = idx + 1;
    let candidate = `${prefix}-${candidateNum}`;
    while (usedNewIds.has(candidate)) {
      candidateNum += 1;
      candidate = `${prefix}-${candidateNum}`;
    }
    usedNewIds.add(candidate);
    idMap.set(st.id, candidate);
  });

  const remap = (target: string | undefined): string | undefined => {
    if (!target) return target;
    return idMap.get(target) ?? target;
  };

  // Apply renamed IDs and remap back-edges / custom targets first
  const renamed: StageDef[] = reordered.map((st) => ({
    ...st,
    id: idMap.get(st.id) ?? st.id,
    next: remap(st.next),
    on_pass: remap(st.on_pass),
    on_retry: remap(st.on_retry),
    on_fail: remap(st.on_fail),
  }));

  // Re-wire sequential forward transitions (`next` or `on_pass`) to match the new order
  return renamed.map((st, idx) => {
    const nextStageId = idx < renamed.length - 1 ? renamed[idx + 1].id : 'done';
    if (st.is_gate || st.verdict_gate) {
      return {
        ...st,
        on_pass: nextStageId,
      };
    }
    return {
      ...st,
      next: nextStageId,
    };
  });
}

/**
 * Reorders steps in a Workflow and auto-renumbers generic `step-N` IDs
 * according to their new 1-based position (preserving custom step IDs).
 */
export function reorderWorkflowSteps(
  steps: WorkflowStepDef[],
  fromIdx: number,
  toIdx: number,
): WorkflowStepDef[] {
  if (
    fromIdx === toIdx ||
    fromIdx < 0 ||
    toIdx < 0 ||
    fromIdx >= steps.length ||
    toIdx >= steps.length
  ) {
    return steps;
  }

  const reordered = steps.map((s) => ({ ...s }));
  const [moved] = reordered.splice(fromIdx, 1);
  reordered.splice(toIdx, 0, moved);

  const usedIds = new Set<string>();
  for (const st of reordered) {
    if (!GENERIC_STEP_RE.test(st.id)) {
      usedIds.add(st.id);
    }
  }

  return reordered.map((st, idx) => {
    if (!GENERIC_STEP_RE.test(st.id)) return st;
    let num = idx + 1;
    let candidate = `step-${num}`;
    while (usedIds.has(candidate)) {
      num += 1;
      candidate = `step-${num}`;
    }
    usedIds.add(candidate);
    return { ...st, id: candidate };
  });
}
