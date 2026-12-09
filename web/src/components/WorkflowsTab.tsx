import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  AlertTriangle,
  ArrowRight,
  Blocks,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Circle,
  Code2,
  FastForward,
  FileCode2,
  GripVertical,
  Loader2,
  Minus,
  MinusCircle,
  Pencil,
  Play,
  Plus,
  Repeat,
  RotateCcw,
  ScrollText,
  ShieldCheck,
  Square,
  Terminal,
  Trash2,
  Workflow,
  X,
  XCircle,
} from 'lucide-react';
import type {
  FailurePolicy,
  GateTemplateDef,
  LoopDef,
  RoleDef,
  StageDef,
  StepOutcomeStatus,
  WorkflowDef,
  WorkflowStepDef,
} from '../types';
import { reorderLoopStages, reorderWorkflowSteps } from '../reorder';
import { LoopFlowDiagram } from './LoopFlowDiagram';
import { MarkdownView } from './MarkdownView';

interface WorkflowsTabProps {
  mode: 'workflows' | 'loops' | 'blocks';
  workflows: WorkflowDef[];
  loops: LoopDef[];
  roles: RoleDef[];
  gateTemplates: GateTemplateDef[];
  selectedWorkflowName: string;
  onSelectWorkflowName: (name: string) => void;
  selectedLoopName: string;
  onSelectLoopName: (name: string) => void;
  openNewSignal: { kind: 'workflow' | 'loop'; seq: number } | null;
  onCreateLoop: (name: string, description: string) => Promise<void>;
  onUpdateLoop: (name: string, patch: Partial<LoopDef>) => Promise<void>;
  onRunLoop: (loopName: string, prompt: string) => Promise<void>;
  onCreateWorkflow: (name: string, description: string) => Promise<void>;
  onUpdateWorkflow: (name: string, patch: Partial<WorkflowDef>) => Promise<void>;
  onRunWorkflow: (name: string) => Promise<void>;
  onControlWorkflow: (name: string, action: string, prompt?: string) => Promise<void>;
  onUpdateRole: (name: string, content: string) => Promise<void>;
  onUpdateGateTemplate: (name: string, patch: Partial<GateTemplateDef>) => Promise<void>;
}

function StepStatusIcon({ status }: { status?: StepOutcomeStatus }) {
  switch (status) {
    case 'running':
      return <Loader2 className="h-4 w-4 shrink-0 animate-spin text-blue-500" />;
    case 'pass':
      return <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-500" />;
    case 'error':
      return <XCircle className="h-4 w-4 shrink-0 text-rose-500" />;
    case 'escalate':
      return <AlertTriangle className="h-4 w-4 shrink-0 text-amber-500" />;
    case 'cancelled':
      return <MinusCircle className="h-4 w-4 shrink-0 text-zinc-400" />;
    case 'skipped':
      return <FastForward className="h-4 w-4 shrink-0 text-zinc-400" />;
    default:
      return <Circle className="h-3.5 w-3.5 shrink-0 text-zinc-400 dark:text-zinc-600" />;
  }
}

function WorkflowRunStatusIcon({
  status,
}: {
  status: 'Running' | 'Paused' | 'Completed' | 'Aborted' | 'Cancelled';
}) {
  switch (status) {
    case 'Running':
      return <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-blue-500" />;
    case 'Paused':
      return <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-amber-500" />;
    case 'Completed':
      return <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-500" />;
    default:
      return <XCircle className="h-3.5 w-3.5 shrink-0 text-rose-500" />;
  }
}

export const WorkflowsTab: React.FC<WorkflowsTabProps> = ({
  mode,
  workflows,
  loops,
  roles,
  gateTemplates,
  selectedWorkflowName,
  onSelectWorkflowName,
  selectedLoopName,
  onSelectLoopName,
  openNewSignal,
  onCreateLoop,
  onUpdateLoop,
  onRunLoop,
  onCreateWorkflow,
  onUpdateWorkflow,
  onRunWorkflow,
  onControlWorkflow,
  onUpdateRole,
  onUpdateGateTemplate,
}) => {
  const [activeBlock, setActiveBlock] = useState<
    { kind: 'role'; name: string } | { kind: 'gate'; name: string }
  >(() =>
    roles[0]
      ? { kind: 'role', name: roles[0].name }
      : { kind: 'gate', name: gateTemplates[0]?.name || '' },
  );

  // Modals
  const [tomlModal, setTomlModal] = useState<{ title: string; content: string } | null>(null);
  const [runLoopModal, setRunLoopModal] = useState<{ loopName: string; prompt: string } | null>(
    null,
  );
  const [runWfConfirm, setRunWfConfirm] = useState<string | null>(null);
  const [newItemModal, setNewItemModal] = useState<{
    kind: 'loop' | 'workflow';
    name: string;
    description: string;
  } | null>(null);
  const [editingStage, setEditingStage] = useState<{
    loopName: string;
    stageIdx: number;
    draft: StageDef;
  } | null>(null);
  const [editingStep, setEditingStep] = useState<{
    wfName: string;
    stepIdx: number;
    draft: WorkflowStepDef;
  } | null>(null);
  const [editingRoleText, setEditingRoleText] = useState<{
    name: string;
    content: string;
  } | null>(null);
  const [editingGate, setEditingGate] = useState<{
    name: string;
    description: string;
    checksText: string;
    gate_mode: 'fail_fast' | 'run_all';
    writes: string;
  } | null>(null);
  const [dragStageIdx, setDragStageIdx] = useState<number | null>(null);
  const [dropStageIdx, setDropStageIdx] = useState<number | null>(null);
  const [dragStepIdx, setDragStepIdx] = useState<number | null>(null);
  const [dropStepIdx, setDropStepIdx] = useState<number | null>(null);

  const lastNewSeq = useRef(-1);
  useEffect(() => {
    if (!openNewSignal || openNewSignal.seq === lastNewSeq.current) return;
    lastNewSeq.current = openNewSignal.seq;
    setNewItemModal({ kind: openNewSignal.kind, name: '', description: '' });
  }, [openNewSignal]);

  const activeWf = useMemo(
    () => workflows.find((w) => w.name === selectedWorkflowName) || workflows[0] || null,
    [workflows, selectedWorkflowName],
  );

  const activeLoop = useMemo(
    () => loops.find((l) => l.name === selectedLoopName) || loops[0] || null,
    [loops, selectedLoopName],
  );

  const activeRole =
    activeBlock.kind === 'role'
      ? roles.find((r) => r.name === activeBlock.name) || roles[0] || null
      : null;

  const activeGate =
    activeBlock.kind === 'gate'
      ? gateTemplates.find((g) => g.name === activeBlock.name) || gateTemplates[0] || null
      : null;

  const loopsByName = useMemo(() => new Map(loops.map((l) => [l.name, l])), [loops]);

  const roleUsage = useMemo(() => {
    const map = new Map<string, string[]>();
    for (const lp of loops) {
      for (const st of lp.stages) {
        if (!st.is_gate && st.role) {
          const list = map.get(st.role) || [];
          if (!list.includes(lp.name)) list.push(lp.name);
          map.set(st.role, list);
        }
      }
    }
    return map;
  }, [loops]);

  const handleAddStage = async (isGate: boolean) => {
    if (!activeLoop) return;
    const baseId = isGate ? 'gate' : 'stage';
    let idx = activeLoop.stages.length + 1;
    let id = `${baseId}-${idx}`;
    while (activeLoop.stages.some((s) => s.id === id)) {
      idx++;
      id = `${baseId}-${idx}`;
    }
    const newStage: StageDef = isGate
      ? {
          id,
          is_gate: true,
          role: '',
          checks: ['npm run lint && npm run build'],
          gate_mode: 'fail_fast',
          expect_fail: false,
          reads: [],
          writes: 'gate.log',
          edits: false,
          verdict_gate: false,
          on_pass: 'done',
          on_fail: activeLoop.stages[0]?.id || 'implement',
        }
      : {
          id,
          is_gate: false,
          role: roles[0]?.name || 'worker',
          checks: [],
          gate_mode: 'fail_fast',
          expect_fail: false,
          reads: ['input.md'],
          edits: true,
          verdict_gate: false,
          next: 'done',
        };
    await onUpdateLoop(activeLoop.name, { stages: [...activeLoop.stages, newStage] });
  };

  const handleRemoveStage = async (idx: number) => {
    if (!activeLoop) return;
    await onUpdateLoop(activeLoop.name, {
      stages: activeLoop.stages.filter((_, i) => i !== idx),
    });
  };

  const handleReorderStage = async (fromIdx: number, toIdx: number) => {
    if (!activeLoop || fromIdx === toIdx) return;
    const nextStages = reorderLoopStages(activeLoop.stages, fromIdx, toIdx);
    await onUpdateLoop(activeLoop.name, { stages: nextStages });
  };

  const handleMoveStage = async (idx: number, dir: -1 | 1) => {
    if (!activeLoop) return;
    const target = idx + dir;
    if (target < 0 || target >= activeLoop.stages.length) return;
    await handleReorderStage(idx, target);
  };

  const handleReorderWorkflowStep = async (fromIdx: number, toIdx: number) => {
    if (!activeWf || fromIdx === toIdx) return;
    const nextSteps = reorderWorkflowSteps(activeWf.steps, fromIdx, toIdx);
    await onUpdateWorkflow(activeWf.name, { steps: nextSteps });
  };

  const openStageEditor = (loop: LoopDef, idx: number) => {
    const st = loop.stages[idx];
    if (!st) return;
    setEditingStage({
      loopName: loop.name,
      stageIdx: idx,
      draft: { ...st, reads: [...st.reads], checks: [...st.checks] },
    });
  };

  const handleAddWorkflowStep = async () => {
    if (!activeWf) return;
    const nextStep: WorkflowStepDef = {
      id: `step-${activeWf.steps.length + 1}`,
      loop_name: loops[0]?.name || 'planner-worker-reviewer',
      input_kind: 'prompt',
      prompt: 'Implement step objective',
      input_file: '',
      on_escalate: 'pause',
      on_error: 'pause',
    };
    await onUpdateWorkflow(activeWf.name, { steps: [...activeWf.steps, nextStep] });
  };

  const handleRemoveWorkflowStep = async (idx: number) => {
    if (!activeWf) return;
    await onUpdateWorkflow(activeWf.name, {
      steps: activeWf.steps.filter((_, i) => i !== idx),
    });
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      {/* WORKFLOWS VIEW */}
      {mode === 'workflows' && (
        <div className="flex min-h-0 flex-1 flex-col gap-4 lg:flex-row">
          {/* Master List */}
          <div className="flex min-h-0 w-full flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620] lg:w-[290px] lg:shrink-0">
            <div className="flex items-center justify-between border-b border-zinc-200 px-3.5 py-2.5 dark:border-zinc-800">
              <div className="flex items-center gap-2 text-xs font-semibold text-zinc-700 dark:text-zinc-200">
                <Workflow className="h-3.5 w-3.5 text-blue-500" />
                <span>Workflows</span>
                <span className="font-mono text-zinc-400 tabular-nums">{workflows.length}</span>
              </div>
              <button
                type="button"
                onClick={() =>
                  setNewItemModal({ kind: 'workflow', name: '', description: '' })
                }
                className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md px-2 py-1 text-xs font-medium text-blue-600 transition-colors hover:bg-blue-600/10 dark:text-blue-400 dark:hover:bg-blue-500/15"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>New</span>
              </button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto p-1.5">
              {workflows.length === 0 ? (
                <div className="px-3 py-8 text-center text-xs text-zinc-500 dark:text-zinc-400">
                  No workflows configured yet.
                </div>
              ) : (
                <div className="space-y-0.5">
                  {workflows.map((wf) => {
                    const isSel = activeWf?.name === wf.name;
                    return (
                      <button
                        key={wf.name}
                        type="button"
                        onClick={() => onSelectWorkflowName(wf.name)}
                        className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left transition-colors ${
                          isSel
                            ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                            : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                        }`}
                      >
                        <div className="flex min-w-0 items-center gap-2">
                          {wf.run_state ? (
                            <WorkflowRunStatusIcon status={wf.run_state.status} />
                          ) : (
                            <Workflow className="h-3.5 w-3.5 shrink-0 opacity-60" />
                          )}
                          <span className="truncate text-sm font-medium">{wf.name}</span>
                        </div>
                        <span className="shrink-0 font-mono text-xs text-zinc-400 tabular-nums">
                          {wf.steps.length}
                        </span>
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          </div>

          {/* Workflow Inspector */}
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620]">
            {activeWf ? (
              <>
                <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
                  <div className="min-w-0">
                    <h2 className="truncate font-display text-base font-semibold tracking-tight text-zinc-900 dark:text-zinc-100">
                      {activeWf.name}
                    </h2>
                    <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                      {activeWf.description || 'Sequential multi-loop workflow'}
                      {activeWf.path ? ` · ${activeWf.path}` : ''}
                    </p>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      onClick={() => void handleAddWorkflowStep()}
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                    >
                      <Plus className="h-3.5 w-3.5" />
                      <span>Add Step</span>
                    </button>
                    <button
                      type="button"
                      onClick={() =>
                        setTomlModal({
                          title: `${activeWf.name}.toml`,
                          content: activeWf.raw_toml,
                        })
                      }
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                    >
                      <Code2 className="h-3.5 w-3.5" />
                      <span>View TOML</span>
                    </button>
                    <button
                      type="button"
                      onClick={() => setRunWfConfirm(activeWf.name)}
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-blue-500"
                    >
                      <Play className="h-3.5 w-3.5" />
                      <span>Run Workflow</span>
                    </button>
                  </div>
                </div>

                <div className="min-h-0 flex-1 overflow-y-auto p-5">
                  {/* Active Run State Banner */}
                  {activeWf.run_state && (
                    <div className="mb-5 flex flex-wrap items-center justify-between gap-3 rounded-lg border border-zinc-200 bg-zinc-50/80 px-4 py-3 dark:border-zinc-800 dark:bg-[#0D1017]">
                      <div className="flex flex-wrap items-center gap-2.5 text-xs">
                        <WorkflowRunStatusIcon status={activeWf.run_state.status} />
                        <span className="font-mono font-medium text-zinc-900 dark:text-zinc-100">
                          {activeWf.run_state.run_id}
                        </span>
                        <span className="text-zinc-400">·</span>
                        <span className="font-medium text-zinc-700 dark:text-zinc-300">
                          {activeWf.run_state.status}
                        </span>
                        <span className="text-zinc-400">·</span>
                        <span className="font-mono text-zinc-500 dark:text-zinc-400">
                          {activeWf.run_state.branch}
                        </span>
                      </div>
                      <div className="flex flex-wrap items-center gap-1.5">
                        {activeWf.run_state.status === 'Running' && (
                          <button
                            type="button"
                            onClick={() => void onControlWorkflow(activeWf.name, 'stop')}
                            className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-rose-500/30 bg-rose-500/10 px-2.5 py-1 text-xs font-medium text-rose-600 transition-colors hover:bg-rose-500/20 dark:text-rose-400"
                          >
                            <Square className="h-3 w-3" />
                            <span>Stop</span>
                          </button>
                        )}
                        {activeWf.run_state.status === 'Paused' && (
                          <>
                            <button
                              type="button"
                              onClick={() => void onControlWorkflow(activeWf.name, 'resume')}
                              className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-emerald-500/30 bg-emerald-500/10 px-2.5 py-1 text-xs font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 dark:text-emerald-400"
                            >
                              <RotateCcw className="h-3 w-3" />
                              <span>Resume</span>
                            </button>
                            <button
                              type="button"
                              onClick={() => void onControlWorkflow(activeWf.name, 'skip')}
                              className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-amber-500/30 bg-amber-500/10 px-2.5 py-1 text-xs font-medium text-amber-700 transition-colors hover:bg-amber-500/20 dark:text-amber-400"
                            >
                              <FastForward className="h-3 w-3" />
                              <span>Skip</span>
                            </button>
                            <button
                              type="button"
                              onClick={() => void onControlWorkflow(activeWf.name, 'abort')}
                              className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-rose-500/30 bg-rose-500/10 px-2.5 py-1 text-xs font-medium text-rose-600 transition-colors hover:bg-rose-500/20 dark:text-rose-400"
                            >
                              <XCircle className="h-3 w-3" />
                              <span>Abort</span>
                            </button>
                          </>
                        )}
                        <button
                          type="button"
                          onClick={() =>
                            setTomlModal({
                              title: `Workflow Log — ${activeWf.run_state?.run_id}`,
                              content: activeWf.run_state?.logs.join('\n') || '(no logs yet)',
                            })
                          }
                          className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-zinc-200 bg-white px-2.5 py-1 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-300 dark:hover:bg-zinc-800"
                        >
                          <ScrollText className="h-3 w-3" />
                          <span>Logs</span>
                        </button>
                      </div>
                    </div>
                  )}

                  {/* Step Chain */}
                  <div className="mb-3 flex items-center justify-between">
                    <span className="text-xs font-semibold uppercase tracking-wider text-zinc-500 dark:text-zinc-400">
                      Step Sequence ({activeWf.steps.length})
                    </span>
                    {activeWf.steps.length > 1 && (
                      <span className="text-xs text-zinc-400 dark:text-zinc-500">
                        Drag steps to reorder
                      </span>
                    )}
                  </div>

                  {activeWf.steps.length === 0 ? (
                    <div className="rounded-lg border border-dashed border-zinc-300 px-4 py-10 text-center text-sm text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
                      No steps yet. Click <span className="font-medium">Add Step</span> to chain a
                      loop.
                    </div>
                  ) : (
                    <div className="space-y-2.5">
                      {activeWf.steps.map((step, idx) => {
                        const loopExists = loopsByName.has(step.loop_name);
                        const stOutcome = activeWf.run_state?.step_statuses[step.id];
                        const isDragging = dragStepIdx === idx;
                        const isDropTarget =
                          dropStepIdx === idx && dragStepIdx !== null && dragStepIdx !== idx;
                        return (
                          <div
                            key={`${step.id}-${idx}`}
                            draggable
                            onDragStart={(e) => {
                              setDragStepIdx(idx);
                              e.dataTransfer.effectAllowed = 'move';
                              e.dataTransfer.setData('text/plain', String(idx));
                            }}
                            onDragOver={(e) => {
                              e.preventDefault();
                              e.dataTransfer.dropEffect = 'move';
                              if (dropStepIdx !== idx) setDropStepIdx(idx);
                            }}
                            onDragLeave={() => {
                              if (dropStepIdx === idx) setDropStepIdx(null);
                            }}
                            onDrop={(e) => {
                              e.preventDefault();
                              const from = dragStepIdx;
                              setDragStepIdx(null);
                              setDropStepIdx(null);
                              if (from !== null && from !== idx) {
                                void handleReorderWorkflowStep(from, idx);
                              }
                            }}
                            onDragEnd={() => {
                              setDragStepIdx(null);
                              setDropStepIdx(null);
                            }}
                            className={`rounded-lg border px-4 py-3 transition-all ${
                              isDragging ? 'opacity-45' : ''
                            } ${
                              isDropTarget
                                ? 'border-blue-500 ring-1 ring-blue-500/40'
                                : loopExists
                                  ? 'border-zinc-200 bg-zinc-50/40 dark:border-zinc-800 dark:bg-[#0E121B]'
                                  : 'border-rose-500/40 bg-rose-500/[0.04]'
                            }`}
                          >
                            <div className="flex flex-wrap items-center justify-between gap-2">
                              <div className="flex min-w-0 flex-wrap items-center gap-2">
                                <GripVertical className="h-3.5 w-3.5 shrink-0 cursor-grab text-zinc-400 active:cursor-grabbing dark:text-zinc-500" />
                                <span className="font-mono text-xs text-zinc-400 tabular-nums">
                                  {String(idx + 1).padStart(2, '0')}
                                </span>
                                {activeWf.run_state && <StepStatusIcon status={stOutcome} />}
                                <span className="font-mono text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                                  {step.id}
                                </span>
                                <ArrowRight className="h-3.5 w-3.5 text-zinc-400" />
                                <span
                                  className={`font-mono text-xs font-medium ${
                                    loopExists
                                      ? 'text-blue-600 dark:text-blue-400'
                                      : 'text-rose-600 dark:text-rose-400'
                                  }`}
                                >
                                  {step.loop_name}
                                  {!loopExists ? ' (missing loop)' : ''}
                                </span>
                              </div>

                              <div className="flex items-center gap-3">
                                <span className="hidden font-mono text-[11px] text-zinc-500 dark:text-zinc-400 sm:inline">
                                  escalate:{step.on_escalate} · error:{step.on_error}
                                </span>
                                <div className="flex items-center gap-1">
                                  <button
                                    type="button"
                                    onClick={() =>
                                      setEditingStep({
                                        wfName: activeWf.name,
                                        stepIdx: idx,
                                        draft: { ...step },
                                      })
                                    }
                                    className="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-1 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-200/70 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-zinc-800 dark:hover:text-zinc-100"
                                  >
                                    <Pencil className="h-3 w-3" />
                                    <span>Edit</span>
                                  </button>
                                  <button
                                    type="button"
                                    onClick={() => void handleRemoveWorkflowStep(idx)}
                                    className="inline-flex cursor-pointer items-center rounded-md p-1 text-zinc-400 transition-colors hover:bg-rose-500/10 hover:text-rose-500"
                                    title="Remove step"
                                  >
                                    <Trash2 className="h-3.5 w-3.5" />
                                  </button>
                                </div>
                              </div>
                            </div>

                            <div className="mt-1.5 truncate text-xs text-zinc-500 dark:text-zinc-400">
                              {step.input_kind === 'input_file'
                                ? `Input file: ${step.input_file || '(empty)'}`
                                : step.prompt || '(empty prompt)'}
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              </>
            ) : (
              <div className="flex flex-1 flex-col items-center justify-center p-8 text-center">
                <Workflow className="mb-3 h-8 w-8 text-zinc-400" />
                <p className="text-sm font-medium text-zinc-700 dark:text-zinc-300">
                  No workflow selected
                </p>
                <p className="mt-1 text-xs text-zinc-500 dark:text-zinc-400">
                  Create a workflow to chain multiple loops sequentially.
                </p>
              </div>
            )}
          </div>
        </div>
      )}

      {/* LOOPS VIEW */}
      {mode === 'loops' && (
        <div className="flex min-h-0 flex-1 flex-col gap-4 lg:flex-row">
          {/* Master List */}
          <div className="flex min-h-0 w-full flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620] lg:w-[290px] lg:shrink-0">
            <div className="flex items-center justify-between border-b border-zinc-200 px-3.5 py-2.5 dark:border-zinc-800">
              <div className="flex items-center gap-2 text-xs font-semibold text-zinc-700 dark:text-zinc-200">
                <Repeat className="h-3.5 w-3.5 text-blue-500" />
                <span>Loops</span>
                <span className="font-mono text-zinc-400 tabular-nums">{loops.length}</span>
              </div>
              <button
                type="button"
                onClick={() => setNewItemModal({ kind: 'loop', name: '', description: '' })}
                className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md px-2 py-1 text-xs font-medium text-blue-600 transition-colors hover:bg-blue-600/10 dark:text-blue-400 dark:hover:bg-blue-500/15"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>New</span>
              </button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto p-1.5">
              <div className="space-y-0.5">
                {loops.map((lp) => {
                  const isSel = activeLoop?.name === lp.name;
                  const hasErrors = lp.validation.errors.length > 0;
                  return (
                    <button
                      key={lp.name}
                      type="button"
                      onClick={() => onSelectLoopName(lp.name)}
                      className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left transition-colors ${
                        isSel
                          ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                          : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                      }`}
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        {hasErrors ? (
                          <AlertCircle className="h-3.5 w-3.5 shrink-0 text-rose-500" />
                        ) : (
                          <Repeat className="h-3.5 w-3.5 shrink-0 opacity-60" />
                        )}
                        <span className="truncate text-sm font-medium">{lp.name}</span>
                      </div>
                      <span className="shrink-0 font-mono text-[11px] text-zinc-400">
                        {lp.origin}
                      </span>
                    </button>
                  );
                })}
              </div>
            </div>
          </div>

          {/* Loop Inspector & Visual Stage Flow */}
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620]">
            {activeLoop ? (
              <>
                <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
                  <div className="min-w-0">
                    <h2 className="truncate font-display text-base font-semibold tracking-tight text-zinc-900 dark:text-zinc-100">
                      {activeLoop.name}
                    </h2>
                    <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                      {activeLoop.description || 'Iterative role & gate loop'} · timeout{' '}
                      <span className="font-mono tabular-nums">
                        {activeLoop.stage_timeout_secs}s
                      </span>{' '}
                      · stall{' '}
                      <span className="font-mono tabular-nums">{activeLoop.stall_secs}s</span>
                    </p>
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    {/* max_cycles stepper */}
                    <div className="inline-flex items-center gap-1 rounded-lg border border-zinc-200 bg-zinc-50 px-2 py-1 text-xs dark:border-zinc-700 dark:bg-zinc-900">
                      <span className="text-zinc-500 dark:text-zinc-400">Cycles</span>
                      <button
                        type="button"
                        onClick={() =>
                          void onUpdateLoop(activeLoop.name, {
                            max_cycles: Math.max(1, activeLoop.max_cycles - 1),
                          })
                        }
                        className="cursor-pointer rounded p-0.5 text-zinc-600 hover:bg-zinc-200 dark:text-zinc-300 dark:hover:bg-zinc-800"
                        title="Decrease max cycles"
                      >
                        <Minus className="h-3 w-3" />
                      </button>
                      <span className="min-w-[1.25rem] text-center font-mono font-semibold text-zinc-900 tabular-nums dark:text-zinc-100">
                        {activeLoop.max_cycles}
                      </span>
                      <button
                        type="button"
                        onClick={() =>
                          void onUpdateLoop(activeLoop.name, {
                            max_cycles: Math.min(20, activeLoop.max_cycles + 1),
                          })
                        }
                        className="cursor-pointer rounded p-0.5 text-zinc-600 hover:bg-zinc-200 dark:text-zinc-300 dark:hover:bg-zinc-800"
                        title="Increase max cycles"
                      >
                        <Plus className="h-3 w-3" />
                      </button>
                    </div>

                    <button
                      type="button"
                      onClick={() =>
                        setTomlModal({
                          title: `${activeLoop.name}.toml`,
                          content: activeLoop.raw_toml,
                        })
                      }
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                    >
                      <Code2 className="h-3.5 w-3.5" />
                      <span>TOML</span>
                    </button>
                    <button
                      type="button"
                      disabled={activeLoop.validation.errors.length > 0}
                      onClick={() =>
                        setRunLoopModal({ loopName: activeLoop.name, prompt: '' })
                      }
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-blue-500 disabled:cursor-not-allowed disabled:opacity-40"
                    >
                      <Play className="h-3.5 w-3.5" />
                      <span>Run Loop</span>
                    </button>
                  </div>
                </div>

                <div className="min-h-0 flex-1 overflow-y-auto p-5">
                  {/* Validation Summary + Interactive SVG Flow Diagram */}
                  <div className="mb-6">
                    <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-2 text-xs">
                        {activeLoop.validation.errors.length > 0 ? (
                          <>
                            <XCircle className="h-4 w-4 text-rose-500" />
                            <span className="font-medium text-rose-600 dark:text-rose-400">
                              Invalid loop · {activeLoop.validation.errors.length} error(s)
                            </span>
                          </>
                        ) : activeLoop.validation.warnings.length > 0 ? (
                          <>
                            <AlertTriangle className="h-4 w-4 text-amber-500" />
                            <span className="font-medium text-amber-600 dark:text-amber-400">
                              Valid with {activeLoop.validation.warnings.length} warning(s)
                            </span>
                          </>
                        ) : (
                          <>
                            <CheckCircle2 className="h-4 w-4 text-emerald-500" />
                            <span className="font-medium text-emerald-600 dark:text-emerald-400">
                              Valid loop · {activeLoop.validation.reachable_stages} reachable
                              stages
                            </span>
                          </>
                        )}
                      </div>
                      <span className="text-xs text-zinc-400 dark:text-zinc-500">
                        Drag nodes to reorder &amp; renumber · Click to edit
                      </span>
                    </div>

                    <LoopFlowDiagram
                      loop={activeLoop}
                      onSelectStage={(idx) => openStageEditor(activeLoop, idx)}
                      onReorderStage={(fromIdx, toIdx) => void handleReorderStage(fromIdx, toIdx)}
                    />

                    {(activeLoop.validation.errors.length > 0 ||
                      activeLoop.validation.warnings.length > 0) && (
                      <div className="mt-2.5 space-y-1 rounded-lg border border-zinc-200 bg-zinc-50/70 px-3.5 py-2.5 text-xs dark:border-zinc-800 dark:bg-[#0D1017]">
                        {activeLoop.validation.errors.map((e, i) => (
                          <div
                            key={`err-${i}`}
                            className="flex items-start gap-2 text-rose-600 dark:text-rose-400"
                          >
                            <XCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                            <span>
                              {e.stage_id ? `[${e.stage_id}] ` : ''}
                              {e.message}
                            </span>
                          </div>
                        ))}
                        {activeLoop.validation.warnings.map((w, i) => (
                          <div
                            key={`warn-${i}`}
                            className="flex items-start gap-2 text-amber-600 dark:text-amber-400"
                          >
                            <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                            <span>
                              {w.stage_id ? `[${w.stage_id}] ` : ''}
                              {w.message}
                            </span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>

                  {/* Stages Header + Add buttons */}
                  <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
                    <span className="text-xs font-semibold uppercase tracking-wider text-zinc-500 dark:text-zinc-400">
                      Stages ({activeLoop.stages.length})
                    </span>
                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        onClick={() => void handleAddStage(false)}
                        className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                      >
                        <Plus className="h-3.5 w-3.5 text-blue-500" />
                        <span>LLM Stage</span>
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleAddStage(true)}
                        className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                      >
                        <Plus className="h-3.5 w-3.5 text-amber-500" />
                        <span>Gate Stage</span>
                      </button>
                    </div>
                  </div>

                  {/* Stage List */}
                  <div className="space-y-2">
                    {activeLoop.stages.map((st, idx) => {
                      const isDragging = dragStageIdx === idx;
                      const isDropTarget =
                        dropStageIdx === idx && dragStageIdx !== null && dragStageIdx !== idx;
                      return (
                        <div
                          key={`${st.id}-${idx}`}
                          draggable
                          onDragStart={(e) => {
                            setDragStageIdx(idx);
                            e.dataTransfer.effectAllowed = 'move';
                            e.dataTransfer.setData('text/plain', String(idx));
                          }}
                          onDragOver={(e) => {
                            e.preventDefault();
                            e.dataTransfer.dropEffect = 'move';
                            if (dropStageIdx !== idx) setDropStageIdx(idx);
                          }}
                          onDragLeave={() => {
                            if (dropStageIdx === idx) setDropStageIdx(null);
                          }}
                          onDrop={(e) => {
                            e.preventDefault();
                            const from = dragStageIdx;
                            setDragStageIdx(null);
                            setDropStageIdx(null);
                            if (from !== null && from !== idx) {
                              void handleReorderStage(from, idx);
                            }
                          }}
                          onDragEnd={() => {
                            setDragStageIdx(null);
                            setDropStageIdx(null);
                          }}
                          className={`rounded-lg border px-4 py-3 transition-all ${
                            isDragging ? 'opacity-45' : ''
                          } ${
                            isDropTarget
                              ? 'border-blue-500 bg-blue-500/[0.04] ring-1 ring-blue-500/40'
                              : 'border-zinc-200 bg-zinc-50/40 hover:border-zinc-300 dark:border-zinc-800 dark:bg-[#0E121B] dark:hover:border-zinc-700'
                          }`}
                        >
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <div className="flex min-w-0 flex-wrap items-center gap-2 text-xs">
                              <GripVertical className="h-3.5 w-3.5 shrink-0 cursor-grab text-zinc-400 active:cursor-grabbing dark:text-zinc-500" />
                              <span className="font-mono text-zinc-400 tabular-nums">
                                {String(idx + 1).padStart(2, '0')}
                              </span>
                            {st.is_gate ? (
                              <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-amber-500" />
                            ) : (
                              <Terminal className="h-3.5 w-3.5 shrink-0 text-blue-500" />
                            )}
                            <span className="font-mono text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                              {st.id}
                            </span>
                            <span className="text-zinc-400">·</span>
                            <span
                              className={
                                st.is_gate
                                  ? 'font-medium text-amber-600 dark:text-amber-400'
                                  : 'font-medium text-blue-600 dark:text-blue-400'
                              }
                            >
                              {st.is_gate ? 'Command Gate' : `Role: ${st.role}`}
                            </span>
                            {(st.provider || st.model) && (
                              <>
                                <span className="text-zinc-400">·</span>
                                <span className="font-mono text-zinc-500 dark:text-zinc-400">
                                  {[st.provider, st.model].filter(Boolean).join(':')}
                                </span>
                              </>
                            )}
                            {st.edits && (
                              <>
                                <span className="text-zinc-400">·</span>
                                <span className="text-emerald-600 dark:text-emerald-400">
                                  edits
                                </span>
                              </>
                            )}
                            {st.verdict_gate && (
                              <>
                                <span className="text-zinc-400">·</span>
                                <span className="text-amber-600 dark:text-amber-400">
                                  verdict gate
                                </span>
                              </>
                            )}
                          </div>

                          <div className="flex items-center gap-0.5">
                            <button
                              type="button"
                              disabled={idx === 0}
                              onClick={() => void handleMoveStage(idx, -1)}
                              className="cursor-pointer rounded p-1 text-zinc-400 transition-colors hover:bg-zinc-200/70 hover:text-zinc-700 disabled:opacity-30 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
                              title="Move up"
                            >
                              <ChevronUp className="h-3.5 w-3.5" />
                            </button>
                            <button
                              type="button"
                              disabled={idx === activeLoop.stages.length - 1}
                              onClick={() => void handleMoveStage(idx, 1)}
                              className="cursor-pointer rounded p-1 text-zinc-400 transition-colors hover:bg-zinc-200/70 hover:text-zinc-700 disabled:opacity-30 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
                              title="Move down"
                            >
                              <ChevronDown className="h-3.5 w-3.5" />
                            </button>
                            <button
                              type="button"
                              onClick={() => openStageEditor(activeLoop, idx)}
                              className="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-1 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-200/70 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-zinc-800 dark:hover:text-zinc-100"
                            >
                              <Pencil className="h-3 w-3" />
                              <span>Edit</span>
                            </button>
                            <button
                              type="button"
                              onClick={() => void handleRemoveStage(idx)}
                              className="cursor-pointer rounded-md p-1 text-zinc-400 transition-colors hover:bg-rose-500/10 hover:text-rose-500"
                              title="Remove stage"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </button>
                          </div>
                        </div>

                        <div className="mt-1.5 truncate font-mono text-xs text-zinc-500 dark:text-zinc-400">
                          {st.is_gate
                            ? `$ ${st.checks.join(' && ') || st.command || '(no checks)'}`
                            : `reads: [${st.reads.join(', ')}]${st.writes ? ` · writes: ${st.writes}` : ''}`}
                        </div>
                      </div>
                      );
                    })}
                  </div>
                </div>
              </>
            ) : (
              <div className="flex flex-1 flex-col items-center justify-center p-8 text-center">
                <Repeat className="mb-3 h-8 w-8 text-zinc-400" />
                <p className="text-sm font-medium text-zinc-700 dark:text-zinc-300">
                  No loop selected
                </p>
              </div>
            )}
          </div>
        </div>
      )}

      {/* BLOCKS (ROLES & GATE TEMPLATES) VIEW */}
      {mode === 'blocks' && (
        <div className="flex min-h-0 flex-1 flex-col gap-4 lg:flex-row">
          {/* Master List */}
          <div className="flex min-h-0 w-full flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620] lg:w-[290px] lg:shrink-0">
            <div className="flex items-center gap-2 border-b border-zinc-200 px-3.5 py-2.5 text-xs font-semibold text-zinc-700 dark:border-zinc-800 dark:text-zinc-200">
              <Blocks className="h-3.5 w-3.5 text-blue-500" />
              <span>Blocks</span>
              <span className="font-mono text-zinc-400 tabular-nums">
                {roles.length + gateTemplates.length}
              </span>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto p-2">
              <div className="px-2 py-1 text-[11px] font-semibold uppercase tracking-wider text-zinc-400 dark:text-zinc-500">
                Roles ({roles.length})
              </div>
              <div className="mb-3 space-y-0.5">
                {roles.map((r) => {
                  const isSel = activeBlock.kind === 'role' && activeBlock.name === r.name;
                  return (
                    <button
                      key={r.name}
                      type="button"
                      onClick={() => {
                        setActiveBlock({ kind: 'role', name: r.name });
                        setEditingRoleText(null);
                      }}
                      className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left transition-colors ${
                        isSel
                          ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                          : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                      }`}
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <FileCode2 className="h-3.5 w-3.5 shrink-0 opacity-65" />
                        <span className="truncate font-mono text-xs font-medium">
                          {r.name}.md
                        </span>
                      </div>
                      <span className="shrink-0 text-[11px] text-zinc-400">{r.origin}</span>
                    </button>
                  );
                })}
              </div>

              <div className="px-2 py-1 text-[11px] font-semibold uppercase tracking-wider text-zinc-400 dark:text-zinc-500">
                Gate Templates ({gateTemplates.length})
              </div>
              <div className="space-y-0.5">
                {gateTemplates.map((g) => {
                  const isSel = activeBlock.kind === 'gate' && activeBlock.name === g.name;
                  return (
                    <button
                      key={g.name}
                      type="button"
                      onClick={() => {
                        setActiveBlock({ kind: 'gate', name: g.name });
                        setEditingGate(null);
                      }}
                      className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left transition-colors ${
                        isSel
                          ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                          : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                      }`}
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-amber-500" />
                        <span className="truncate font-mono text-xs font-medium">{g.name}</span>
                      </div>
                      <span className="shrink-0 font-mono text-[11px] text-zinc-400 tabular-nums">
                        {g.checks.length} chk
                      </span>
                    </button>
                  );
                })}
              </div>
            </div>
          </div>

          {/* Block Inspector */}
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620]">
            {activeRole && (
              <>
                <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
                  <div>
                    <h2 className="font-mono text-base font-semibold text-zinc-900 dark:text-zinc-100">
                      {activeRole.name}.md
                    </h2>
                    <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                      Used in {(roleUsage.get(activeRole.name) || []).join(', ') || 'no loops'} ·
                      verdict tag{' '}
                      <span
                        className={
                          activeRole.has_verdict_marker
                            ? 'text-emerald-600 dark:text-emerald-400'
                            : 'text-amber-600 dark:text-amber-400'
                        }
                      >
                        {activeRole.has_verdict_marker ? 'present' : 'absent'}
                      </span>
                      {activeRole.default_provider_model
                        ? ` · default ${activeRole.default_provider_model}`
                        : ''}
                    </p>
                  </div>

                  {editingRoleText ? (
                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        onClick={() => setEditingRoleText(null)}
                        className="cursor-pointer rounded-lg border border-zinc-200 px-3 py-1.5 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                      >
                        Cancel
                      </button>
                      <button
                        type="button"
                        onClick={async () => {
                          await onUpdateRole(editingRoleText.name, editingRoleText.content);
                          setEditingRoleText(null);
                        }}
                        className="cursor-pointer rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-blue-500"
                      >
                        Save Prompt
                      </button>
                    </div>
                  ) : (
                    <button
                      type="button"
                      onClick={() =>
                        setEditingRoleText({
                          name: activeRole.name,
                          content: activeRole.content,
                        })
                      }
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-3 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      <span>Edit Prompt</span>
                    </button>
                  )}
                </div>

                <div className="min-h-0 flex-1 overflow-y-auto p-5">
                  {editingRoleText ? (
                    <textarea
                      rows={18}
                      value={editingRoleText.content}
                      onChange={(e) =>
                        setEditingRoleText({
                          ...editingRoleText,
                          content: e.target.value,
                        })
                      }
                      className="h-full min-h-[360px] w-full resize-none rounded-lg border border-zinc-200 bg-zinc-50 p-3.5 font-mono text-xs leading-6 text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                    />
                  ) : (
                    <MarkdownView content={activeRole.content} />
                  )}
                </div>
              </>
            )}

            {activeGate && (
              <>
                <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
                  <div>
                    <h2 className="font-mono text-base font-semibold text-zinc-900 dark:text-zinc-100">
                      {activeGate.name}
                    </h2>
                    <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                      {activeGate.description} · mode{' '}
                      <span className="font-mono">{activeGate.gate_mode}</span>
                      {activeGate.writes ? ` · writes ${activeGate.writes}` : ''}
                    </p>
                  </div>

                  {editingGate ? (
                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        onClick={() => setEditingGate(null)}
                        className="cursor-pointer rounded-lg border border-zinc-200 px-3 py-1.5 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                      >
                        Cancel
                      </button>
                      <button
                        type="button"
                        onClick={async () => {
                          await onUpdateGateTemplate(editingGate.name, {
                            description: editingGate.description,
                            checks: editingGate.checksText
                              .split('\n')
                              .map((s) => s.trim())
                              .filter(Boolean),
                            gate_mode: editingGate.gate_mode,
                            writes: editingGate.writes || null,
                          });
                          setEditingGate(null);
                        }}
                        className="cursor-pointer rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-blue-500"
                      >
                        Save Gate
                      </button>
                    </div>
                  ) : (
                    <button
                      type="button"
                      onClick={() =>
                        setEditingGate({
                          name: activeGate.name,
                          description: activeGate.description,
                          checksText: activeGate.checks.join('\n'),
                          gate_mode: activeGate.gate_mode,
                          writes: activeGate.writes || '',
                        })
                      }
                      className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-3 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      <span>Edit Gate</span>
                    </button>
                  )}
                </div>

                <div className="min-h-0 flex-1 overflow-y-auto p-5">
                  {editingGate ? (
                    <div className="max-w-2xl space-y-4">
                      <div>
                        <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                          Description
                        </label>
                        <input
                          type="text"
                          value={editingGate.description}
                          onChange={(e) =>
                            setEditingGate({ ...editingGate, description: e.target.value })
                          }
                          className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                        />
                      </div>

                      <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                        <div>
                          <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                            Gate Mode
                          </label>
                          <select
                            value={editingGate.gate_mode}
                            onChange={(e) =>
                              setEditingGate({
                                ...editingGate,
                                gate_mode: e.target.value as 'fail_fast' | 'run_all',
                              })
                            }
                            className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                          >
                            <option value="fail_fast">fail_fast</option>
                            <option value="run_all">run_all</option>
                          </select>
                        </div>
                        <div>
                          <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                            Output Artifact (writes)
                          </label>
                          <input
                            type="text"
                            value={editingGate.writes}
                            onChange={(e) =>
                              setEditingGate({ ...editingGate, writes: e.target.value })
                            }
                            placeholder="gate.log"
                            className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                          />
                        </div>
                      </div>

                      <div>
                        <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                          Shell Commands (one per line)
                        </label>
                        <textarea
                          rows={6}
                          value={editingGate.checksText}
                          onChange={(e) =>
                            setEditingGate({ ...editingGate, checksText: e.target.value })
                          }
                          className="w-full rounded-lg border border-zinc-200 bg-zinc-50 p-3 font-mono text-xs leading-6 text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                        />
                      </div>
                    </div>
                  ) : (
                    <div>
                      <div className="mb-2.5 text-xs font-semibold uppercase tracking-wider text-zinc-500 dark:text-zinc-400">
                        Verification Commands ({activeGate.checks.length})
                      </div>
                      <div className="space-y-2">
                        {activeGate.checks.map((cmd, i) => (
                          <div
                            key={i}
                            className="flex items-center gap-2.5 rounded-lg border border-zinc-200 bg-zinc-50 px-3.5 py-2.5 font-mono text-xs text-zinc-800 dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-200"
                          >
                            <span className="select-none text-amber-500">$</span>
                            <span className="break-all">{cmd}</span>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}
                </div>
              </>
            )}
          </div>
        </div>
      )}

      {/* MODAL: TOML / Log Viewer */}
      {tomlModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setTomlModal(null)}
        >
          <div
            className="flex max-h-[82vh] w-full max-w-3xl flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <span className="font-mono text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                {tomlModal.title}
              </span>
              <button
                type="button"
                onClick={() => setTomlModal(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-zinc-800 dark:hover:text-zinc-200"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <pre className="min-h-0 flex-1 overflow-auto bg-zinc-50 p-5 font-mono text-xs leading-6 text-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-200">
              {tomlModal.content}
            </pre>
          </div>
        </div>
      )}

      {/* MODAL: New Loop / Workflow */}
      {newItemModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setNewItemModal(null)}
        >
          <div
            className="w-full max-w-md overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <h3 className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                {newItemModal.kind === 'loop' ? 'New Loop' : 'New Workflow'}
              </h3>
              <button
                type="button"
                onClick={() => setNewItemModal(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 dark:hover:bg-zinc-800"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <form
              onSubmit={async (e) => {
                e.preventDefault();
                const cleanName = newItemModal.name.trim();
                if (!cleanName) return;
                if (newItemModal.kind === 'loop') {
                  await onCreateLoop(cleanName, newItemModal.description.trim());
                  onSelectLoopName(cleanName);
                } else {
                  await onCreateWorkflow(cleanName, newItemModal.description.trim());
                  onSelectWorkflowName(cleanName);
                }
                setNewItemModal(null);
              }}
              className="space-y-4 p-5"
            >
              <div>
                <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                  Slug Name
                </label>
                <input
                  type="text"
                  required
                  autoFocus
                  value={newItemModal.name}
                  onChange={(e) =>
                    setNewItemModal({ ...newItemModal, name: e.target.value })
                  }
                  placeholder={
                    newItemModal.kind === 'loop' ? 'e.g. fast-fix-loop' : 'e.g. release-pipeline'
                  }
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                />
              </div>
              <div>
                <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                  Description
                </label>
                <input
                  type="text"
                  value={newItemModal.description}
                  onChange={(e) =>
                    setNewItemModal({ ...newItemModal, description: e.target.value })
                  }
                  placeholder="Short summary of what this runs"
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                />
              </div>
              <div className="flex justify-end gap-2 pt-1">
                <button
                  type="button"
                  onClick={() => setNewItemModal(null)}
                  className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  className="cursor-pointer rounded-lg bg-blue-600 px-3.5 py-2 text-xs font-medium text-white hover:bg-blue-500"
                >
                  Create
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* MODAL: Run Loop */}
      {runLoopModal && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setRunLoopModal(null)}
        >
          <div
            className="w-full max-w-lg overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <h3 className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                Run Loop: <span className="font-mono text-blue-500">{runLoopModal.loopName}</span>
              </h3>
              <button
                type="button"
                onClick={() => setRunLoopModal(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 dark:hover:bg-zinc-800"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <form
              onSubmit={async (e) => {
                e.preventDefault();
                await onRunLoop(runLoopModal.loopName, runLoopModal.prompt.trim());
                setRunLoopModal(null);
              }}
              className="space-y-4 p-5"
            >
              <div>
                <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                  Input Prompt (optional)
                </label>
                <textarea
                  rows={4}
                  autoFocus
                  value={runLoopModal.prompt}
                  onChange={(e) =>
                    setRunLoopModal({ ...runLoopModal, prompt: e.target.value })
                  }
                  placeholder="Describe the objective for this ad-hoc loop run..."
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 p-3 text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                />
              </div>
              <div className="flex justify-end gap-2">
                <button
                  type="button"
                  onClick={() => setRunLoopModal(null)}
                  className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-blue-600 px-3.5 py-2 text-xs font-medium text-white hover:bg-blue-500"
                >
                  <Play className="h-3.5 w-3.5" />
                  <span>Start Run</span>
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* MODAL: Run Workflow Confirmation */}
      {runWfConfirm && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setRunWfConfirm(null)}
        >
          <div
            className="w-full max-w-md overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <h3 className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                Start Workflow Execution
              </h3>
            </div>
            <div className="p-5 text-sm text-zinc-600 dark:text-zinc-300">
              Run <span className="font-mono font-semibold text-blue-500">{runWfConfirm}</span>{' '}
              across its configured sequential steps?
            </div>
            <div className="flex justify-end gap-2 border-t border-zinc-200 px-5 py-3 dark:border-zinc-800">
              <button
                type="button"
                onClick={() => setRunWfConfirm(null)}
                className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-1.5 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={async () => {
                  const target = runWfConfirm;
                  setRunWfConfirm(null);
                  await onRunWorkflow(target);
                }}
                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-blue-600 px-3.5 py-1.5 text-xs font-medium text-white hover:bg-blue-500"
              >
                <Play className="h-3.5 w-3.5" />
                <span>Run Workflow</span>
              </button>
            </div>
          </div>
        </div>
      )}

      {/* MODAL: Edit Loop Stage */}
      {editingStage && activeLoop && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setEditingStage(null)}
        >
          <div
            className="flex max-h-[88vh] w-full max-w-xl flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <h3 className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                Edit Stage:{' '}
                <span className="font-mono text-blue-500">{editingStage.draft.id}</span>
              </h3>
              <button
                type="button"
                onClick={() => setEditingStage(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 dark:hover:bg-zinc-800"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <form
              onSubmit={async (e) => {
                e.preventDefault();
                const copy = [...activeLoop.stages];
                copy[editingStage.stageIdx] = editingStage.draft;
                await onUpdateLoop(editingStage.loopName, { stages: copy });
                setEditingStage(null);
              }}
              className="min-h-0 flex-1 space-y-4 overflow-y-auto p-5"
            >
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                    Stage ID
                  </label>
                  <input
                    type="text"
                    required
                    value={editingStage.draft.id}
                    onChange={(e) =>
                      setEditingStage({
                        ...editingStage,
                        draft: { ...editingStage.draft, id: e.target.value },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                </div>
                {!editingStage.draft.is_gate ? (
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                      Role
                    </label>
                    <select
                      value={editingStage.draft.role}
                      onChange={(e) =>
                        setEditingStage({
                          ...editingStage,
                          draft: { ...editingStage.draft, role: e.target.value },
                        })
                      }
                      className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                    >
                      {roles.map((r) => (
                        <option key={r.name} value={r.name}>
                          {r.name}
                        </option>
                      ))}
                    </select>
                  </div>
                ) : (
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                      Gate Mode
                    </label>
                    <select
                      value={editingStage.draft.gate_mode}
                      onChange={(e) =>
                        setEditingStage({
                          ...editingStage,
                          draft: {
                            ...editingStage.draft,
                            gate_mode: e.target.value as 'fail_fast' | 'run_all',
                          },
                        })
                      }
                      className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                    >
                      <option value="fail_fast">fail_fast</option>
                      <option value="run_all">run_all</option>
                    </select>
                  </div>
                )}
              </div>

              {editingStage.draft.is_gate ? (
                <>
                  <div>
                    <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                      Shell Checks (one per line)
                    </label>
                    <textarea
                      rows={4}
                      value={editingStage.draft.checks.join('\n')}
                      onChange={(e) =>
                        setEditingStage({
                          ...editingStage,
                          draft: {
                            ...editingStage.draft,
                            checks: e.target.value.split('\n'),
                          },
                        })
                      }
                      className="w-full rounded-lg border border-zinc-200 bg-zinc-50 p-3 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                    />
                  </div>
                  <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        on_pass
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.on_pass || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, on_pass: e.target.value || undefined },
                          })
                        }
                        placeholder="done"
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        on_fail
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.on_fail || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, on_fail: e.target.value || undefined },
                          })
                        }
                        placeholder="implement"
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                  </div>
                </>
              ) : (
                <>
                  <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        Provider (optional)
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.provider || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: {
                              ...editingStage.draft,
                              provider: e.target.value || undefined,
                            },
                          })
                        }
                        placeholder="e.g. anthropic"
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        Model (optional)
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.model || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, model: e.target.value || undefined },
                          })
                        }
                        placeholder="e.g. sonnet"
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-6">
                    <label className="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-zinc-700 dark:text-zinc-300">
                      <input
                        type="checkbox"
                        checked={editingStage.draft.edits}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, edits: e.target.checked },
                          })
                        }
                        className="rounded border-zinc-300 text-blue-600 focus:ring-blue-500"
                      />
                      Allows file edits
                    </label>
                    <label className="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-zinc-700 dark:text-zinc-300">
                      <input
                        type="checkbox"
                        checked={editingStage.draft.verdict_gate}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, verdict_gate: e.target.checked },
                          })
                        }
                        className="rounded border-zinc-300 text-blue-600 focus:ring-blue-500"
                      />
                      Verdict gate (PASS / RETRY)
                    </label>
                  </div>

                  {editingStage.draft.verdict_gate ? (
                    <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                      <div>
                        <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                          on_pass
                        </label>
                        <input
                          type="text"
                          value={editingStage.draft.on_pass || ''}
                          onChange={(e) =>
                            setEditingStage({
                              ...editingStage,
                              draft: {
                                ...editingStage.draft,
                                on_pass: e.target.value || undefined,
                              },
                            })
                          }
                          placeholder="done"
                          className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                        />
                      </div>
                      <div>
                        <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                          on_retry
                        </label>
                        <input
                          type="text"
                          value={editingStage.draft.on_retry || ''}
                          onChange={(e) =>
                            setEditingStage({
                              ...editingStage,
                              draft: {
                                ...editingStage.draft,
                                on_retry: e.target.value || undefined,
                              },
                            })
                          }
                          placeholder="implement"
                          className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                        />
                      </div>
                    </div>
                  ) : (
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        next
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.next || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, next: e.target.value || undefined },
                          })
                        }
                        placeholder="done"
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                  )}

                  <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        reads (comma separated)
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.reads.join(', ')}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: {
                              ...editingStage.draft,
                              reads: e.target.value
                                .split(',')
                                .map((s) => s.trim())
                                .filter(Boolean),
                            },
                          })
                        }
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                        writes (optional)
                      </label>
                      <input
                        type="text"
                        value={editingStage.draft.writes || ''}
                        onChange={(e) =>
                          setEditingStage({
                            ...editingStage,
                            draft: { ...editingStage.draft, writes: e.target.value || undefined },
                          })
                        }
                        className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                      />
                    </div>
                  </div>
                </>
              )}

              <div className="flex justify-end gap-2 pt-2">
                <button
                  type="button"
                  onClick={() => setEditingStage(null)}
                  className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  className="cursor-pointer rounded-lg bg-blue-600 px-3.5 py-2 text-xs font-medium text-white hover:bg-blue-500"
                >
                  Save Stage
                </button>
              </div>
            </form>
          </div>
        </div>
      )}

      {/* MODAL: Edit Workflow Step */}
      {editingStep && activeWf && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setEditingStep(null)}
        >
          <div
            className="w-full max-w-lg overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
              <h3 className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                Edit Step: <span className="font-mono text-blue-500">{editingStep.draft.id}</span>
              </h3>
              <button
                type="button"
                onClick={() => setEditingStep(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 dark:hover:bg-zinc-800"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <form
              onSubmit={async (e) => {
                e.preventDefault();
                const copy = [...activeWf.steps];
                copy[editingStep.stepIdx] = editingStep.draft;
                await onUpdateWorkflow(editingStep.wfName, { steps: copy });
                setEditingStep(null);
              }}
              className="space-y-4 p-5"
            >
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                    Step ID
                  </label>
                  <input
                    type="text"
                    required
                    value={editingStep.draft.id}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: { ...editingStep.draft, id: e.target.value },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                </div>
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                    Loop
                  </label>
                  <select
                    value={editingStep.draft.loop_name}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: { ...editingStep.draft, loop_name: e.target.value },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  >
                    {loops.map((l) => (
                      <option key={l.name} value={l.name}>
                        {l.name}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div>
                <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                  Input Source
                </label>
                <div className="mb-2 inline-flex rounded-lg border border-zinc-200 bg-zinc-100/70 p-0.5 dark:border-zinc-700 dark:bg-[#0B0E14]">
                  {(['prompt', 'input_file'] as const).map((kind) => (
                    <button
                      key={kind}
                      type="button"
                      onClick={() =>
                        setEditingStep({
                          ...editingStep,
                          draft: { ...editingStep.draft, input_kind: kind },
                        })
                      }
                      className={`cursor-pointer rounded-md px-3 py-1 text-xs font-medium transition-colors ${
                        editingStep.draft.input_kind === kind
                          ? 'bg-white text-zinc-900 shadow-xs dark:bg-zinc-800 dark:text-zinc-100'
                          : 'text-zinc-500 dark:text-zinc-400'
                      }`}
                    >
                      {kind === 'prompt' ? 'Inline Prompt' : 'Input File'}
                    </button>
                  ))}
                </div>
                {editingStep.draft.input_kind === 'input_file' ? (
                  <input
                    type="text"
                    value={editingStep.draft.input_file}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: { ...editingStep.draft, input_file: e.target.value },
                      })
                    }
                    placeholder="docs/spec.md"
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                ) : (
                  <textarea
                    rows={3}
                    value={editingStep.draft.prompt}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: { ...editingStep.draft, prompt: e.target.value },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 p-3 text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                )}
              </div>

              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                    on_escalate
                  </label>
                  <select
                    value={editingStep.draft.on_escalate}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: {
                          ...editingStep.draft,
                          on_escalate: e.target.value as FailurePolicy,
                        },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  >
                    <option value="pause">pause</option>
                    <option value="continue">continue</option>
                    <option value="abort">abort</option>
                  </select>
                </div>
                <div>
                  <label className="mb-1.5 block text-xs font-medium text-zinc-600 dark:text-zinc-400">
                    on_error
                  </label>
                  <select
                    value={editingStep.draft.on_error}
                    onChange={(e) =>
                      setEditingStep({
                        ...editingStep,
                        draft: {
                          ...editingStep.draft,
                          on_error: e.target.value as FailurePolicy,
                        },
                      })
                    }
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-sm text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#0B0E14] dark:text-zinc-100"
                  >
                    <option value="pause">pause</option>
                    <option value="continue">continue</option>
                    <option value="abort">abort</option>
                  </select>
                </div>
              </div>

              <div className="flex justify-end gap-2 pt-2">
                <button
                  type="button"
                  onClick={() => setEditingStep(null)}
                  className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
                >
                  Cancel
                </button>
                <button
                  type="submit"
                  className="cursor-pointer rounded-lg bg-blue-600 px-3.5 py-2 text-xs font-medium text-white hover:bg-blue-500"
                >
                  Save Step
                </button>
              </div>
            </form>
          </div>
        </div>
      )}
    </div>
  );
};
