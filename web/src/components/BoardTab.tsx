import React, { useMemo, useState } from 'react';
import {
  AlertCircle,
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Circle,
  CircleDashed,
  Clock,
  FileCode2,
  Filter,
  GripVertical,
  Kanban,
  LayoutList,
  Loader2,
  MinusCircle,
  Network,
  Pencil,
  Play,
  RefreshCw,
  ScrollText,
  Search,
  Sparkles,
  Square,
  Trash2,
  X,
  XCircle,
} from 'lucide-react';
import {
  formatDurationMs,
  getTicketStatusMeta,
  isCompleteStatus,
  ticketBoardColumn,
} from '../themes';
import type {
  LoopDef,
  LoopRunRecord,
  ProjectInfo,
  TicketRecord,
  TicketStatus,
} from '../types';
import { MANUAL_STATUS_TARGETS } from '../types';
import type { BoardViewMode } from './CommandPalette';
import { MarkdownView } from './MarkdownView';
import { TicketDagView } from './TicketDagView';

export type SelectedBoardItem =
  | { kind: 'ticket'; id: string }
  | { kind: 'run'; runId: string }
  | null;

interface BoardTabProps {
  projects: ProjectInfo[];
  activeProjectKey: string;
  tickets: TicketRecord[];
  loopRuns: LoopRunRecord[];
  loops: LoopDef[];
  viewMode: BoardViewMode;
  onChangeViewMode: (mode: BoardViewMode) => void;
  selected: SelectedBoardItem;
  onSelect: (item: SelectedBoardItem) => void;
  doneCollapsed: boolean;
  onToggleDone: () => void;
  onSync: () => Promise<void>;
  onCreateTicket: (payload: {
    title: string;
    feature: string;
    workflow: string;
    blocked_by: string[];
    briefing_md: string;
    is_general: boolean;
  }) => Promise<void>;
  onUpdateTicket: (id: string, patch: Partial<TicketRecord>) => Promise<void>;
  onDeleteTicket: (id: string) => Promise<void>;
  onLaunchLoop: (ticketId: string) => Promise<void>;
  onStopRun: (runId: string) => Promise<void>;
  onAskSummarize: (ticketId: string) => void;
  openModalSignal: { type: 'new' | 'edit' | 'status' | 'logs' | 'delete'; seq: number } | null;
}

function detectCycles(tickets: TicketRecord[]): string[][] {
  const byId = new Map(tickets.map((t) => [t.id, t]));
  const color = new Map<string, number>();
  const stack: string[] = [];
  const cycles: string[][] = [];

  const dfs = (id: string) => {
    color.set(id, 1);
    stack.push(id);
    const t = byId.get(id);
    if (t) {
      for (const dep of t.blocked_by) {
        if (!byId.has(dep)) continue;
        const c = color.get(dep) ?? 0;
        if (c === 1) {
          const idx = stack.indexOf(dep);
          if (idx !== -1) {
            cycles.push([...stack.slice(idx), dep]);
          }
        } else if (c === 0) {
          dfs(dep);
        }
      }
    }
    stack.pop();
    color.set(id, 2);
  };

  for (const t of tickets) {
    if ((color.get(t.id) ?? 0) === 0) dfs(t.id);
  }
  return cycles;
}

function StatusGlyph({ status, className = 'h-3.5 w-3.5' }: { status: TicketStatus; className?: string }) {
  switch (status) {
    case 'running':
      return <Loader2 className={`${className} animate-spin text-blue-500`} />;
    case 'ready':
      return <Circle className={`${className} text-sky-500`} />;
    case 'needs_decision':
      return <AlertCircle className={`${className} text-amber-500`} />;
    case 'failed':
      return <XCircle className={`${className} text-red-500`} />;
    case 'backlog':
      return <CircleDashed className={`${className} text-zinc-400 dark:text-zinc-500`} />;
    case 'done':
    case 'merged':
      return <CheckCircle2 className={`${className} text-emerald-500`} />;
    case 'cancelled':
      return <MinusCircle className={`${className} text-zinc-400 dark:text-zinc-500`} />;
  }
}

export const BoardTab: React.FC<BoardTabProps> = ({
  projects,
  activeProjectKey,
  tickets,
  loopRuns,
  loops,
  viewMode,
  onChangeViewMode,
  selected,
  onSelect,
  doneCollapsed,
  onToggleDone,
  onSync,
  onCreateTicket,
  onUpdateTicket,
  onDeleteTicket,
  onLaunchLoop,
  onStopRun,
  onAskSummarize,
  openModalSignal,
}) => {
  // Filters
  const [searchQuery, setSearchQuery] = useState('');
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [featureFilter, setFeatureFilter] = useState<string>('all');
  const [onlyBlocked, setOnlyBlocked] = useState(false);
  const [syncing, setSyncing] = useState(false);

  // Drag & Drop state
  const [draggingTicketId, setDraggingTicketId] = useState<string | null>(null);
  const [dropColumnKey, setDropColumnKey] = useState<string | null>(null);

  // Modals
  const [modal, setModal] = useState<
    | null
    | { kind: 'new' }
    | { kind: 'edit'; ticket: TicketRecord }
    | { kind: 'status'; ticket: TicketRecord }
    | { kind: 'logs'; run: LoopRunRecord; activeLogIdx: number }
    | { kind: 'delete'; ticket: TicketRecord; dependents: number }
    | { kind: 'launch_drop'; ticket: TicketRecord }
  >(null);

  // Form state
  const [formTitle, setFormTitle] = useState('');
  const [formFeature, setFormFeature] = useState('general');
  const [formLoop, setFormLoop] = useState('planner-worker-reviewer');
  const [formPriority, setFormPriority] = useState('normal');
  const [formBlockedBy, setFormBlockedBy] = useState('');
  const [formFiles, setFormFiles] = useState('');
  const [formGateCmds, setFormGateCmds] = useState('');
  const [formBriefing, setFormBriefing] = useState('');
  const [formError, setFormError] = useState<string | null>(null);

  const ticketsById = useMemo(() => new Map(tickets.map((t) => [t.id, t])), [tickets]);
  const runsById = useMemo(() => new Map(loopRuns.map((r) => [r.run_id, r])), [loopRuns]);

  const activeProject = projects.find((p) => p.key === activeProjectKey) || projects[0];
  const isGeneralTab = Boolean(activeProject?.is_general);

  const projectTickets = useMemo(() => {
    return tickets.filter((t) =>
      isGeneralTab ? !t.repo_root : t.repo_root === activeProjectKey,
    );
  }, [tickets, activeProjectKey, isGeneralTab]);

  const availableFeatures = useMemo(() => {
    const set = new Set(projectTickets.map((t) => t.feature));
    return Array.from(set).sort();
  }, [projectTickets]);

  const unmetFor = (t: TicketRecord): string[] =>
    t.blocked_by.filter((depId) => {
      const dep = ticketsById.get(depId);
      return !dep || !isCompleteStatus(dep.status);
    });

  const filteredTickets = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    return projectTickets.filter((t) => {
      if (statusFilter !== 'all' && t.status !== statusFilter) return false;
      if (featureFilter !== 'all' && t.feature !== featureFilter) return false;
      if (onlyBlocked) {
        const unmet = t.blocked_by.filter((depId) => {
          const dep = ticketsById.get(depId);
          return !dep || !isCompleteStatus(dep.status);
        });
        if (unmet.length === 0 || isCompleteStatus(t.status)) return false;
      }
      if (q) {
        const match =
          t.id.toLowerCase().includes(q) ||
          t.title.toLowerCase().includes(q) ||
          t.feature.toLowerCase().includes(q) ||
          t.briefing_md.toLowerCase().includes(q);
        if (!match) return false;
      }
      return true;
    });
  }, [projectTickets, searchQuery, statusFilter, featureFilter, onlyBlocked, ticketsById]);

  const hasFilters =
    Boolean(searchQuery.trim()) ||
    statusFilter !== 'all' ||
    featureFilter !== 'all' ||
    onlyBlocked;

  const clearFilters = () => {
    setSearchQuery('');
    setStatusFilter('all');
    setFeatureFilter('all');
    setOnlyBlocked(false);
  };

  const standaloneRuns = useMemo(() => {
    const linked = new Set(
      tickets.map((t) => t.active_loop_run_id).filter((x): x is string => Boolean(x)),
    );
    return loopRuns
      .filter((r) => !r.ticket_id && !linked.has(r.run_id))
      .slice(0, 10);
  }, [tickets, loopRuns]);

  const grouped = useMemo(() => {
    const inProgress: TicketRecord[] = [];
    const readyBlocked: TicketRecord[] = [];
    const backlog: TicketRecord[] = [];
    const done: TicketRecord[] = [];
    for (const t of filteredTickets) {
      const col = ticketBoardColumn(t.status);
      if (col === 'in_progress') inProgress.push(t);
      else if (col === 'ready_blocked') readyBlocked.push(t);
      else if (col === 'backlog') backlog.push(t);
      else done.push(t);
    }
    return { inProgress, readyBlocked, backlog, done };
  }, [filteredTickets]);

  const cycles = useMemo(() => detectCycles(projectTickets), [projectTickets]);

  const selectedTicket =
    selected?.kind === 'ticket' ? ticketsById.get(selected.id) ?? null : null;
  const selectedRun =
    selected?.kind === 'run'
      ? runsById.get(selected.runId) ?? null
      : selectedTicket?.active_loop_run_id
        ? runsById.get(selectedTicket.active_loop_run_id) ?? null
        : null;

  const ticketLoopActive = Boolean(
    selectedTicket?.active_loop_run_id &&
      runsById.get(selectedTicket.active_loop_run_id)?.status === 'RUNNING',
  );

  const openNewModal = () => {
    setFormTitle('');
    setFormFeature('general');
    setFormLoop(loops[0]?.name || 'planner-worker-reviewer');
    setFormPriority('normal');
    setFormBlockedBy('');
    setFormFiles('');
    setFormGateCmds('');
    setFormBriefing('');
    setFormError(null);
    setModal({ kind: 'new' });
  };

  const openEditModal = (t: TicketRecord) => {
    if (
      t.active_loop_run_id &&
      runsById.get(t.active_loop_run_id)?.status === 'RUNNING'
    ) {
      return;
    }
    setFormTitle(t.title);
    setFormFeature(t.feature);
    setFormLoop(t.workflow || '');
    setFormPriority(t.priority || 'normal');
    setFormBlockedBy(t.blocked_by.join(', '));
    setFormFiles(t.files.join(', '));
    setFormGateCmds(t.gate_cmds.join(' ; '));
    setFormBriefing(t.briefing_md);
    setFormError(null);
    setModal({ kind: 'edit', ticket: t });
  };

  const openDeleteModal = (t: TicketRecord) => {
    const dependents = tickets.filter(
      (other) => other.id !== t.id && other.blocked_by.includes(t.id),
    ).length;
    setModal({ kind: 'delete', ticket: t, dependents });
  };

  const lastSignalSeq = React.useRef<number>(-1);
  React.useEffect(() => {
    if (!openModalSignal || openModalSignal.seq === lastSignalSeq.current) return;
    lastSignalSeq.current = openModalSignal.seq;
    if (openModalSignal.type === 'new') {
      openNewModal();
    } else if (openModalSignal.type === 'edit' && selectedTicket) {
      openEditModal(selectedTicket);
    } else if (openModalSignal.type === 'status' && selectedTicket && !ticketLoopActive) {
      setModal({ kind: 'status', ticket: selectedTicket });
    } else if (openModalSignal.type === 'logs' && selectedRun) {
      setModal({ kind: 'logs', run: selectedRun, activeLogIdx: 0 });
    } else if (openModalSignal.type === 'delete' && selectedTicket && !ticketLoopActive) {
      openDeleteModal(selectedTicket);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [openModalSignal]);

  const handleSaveTicketForm = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!formTitle.trim()) {
      setFormError('Title is required');
      return;
    }
    const blockedArr = formBlockedBy
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    const filesArr = formFiles
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    const gateArr = formGateCmds
      .split(';')
      .map((s) => s.trim())
      .filter(Boolean);

    try {
      if (modal?.kind === 'new') {
        await onCreateTicket({
          title: formTitle.trim(),
          feature: formFeature.trim() || 'general',
          workflow: formLoop.trim() || 'planner-worker-reviewer',
          blocked_by: blockedArr,
          briefing_md: formBriefing,
          is_general: isGeneralTab,
        });
      } else if (modal?.kind === 'edit') {
        await onUpdateTicket(modal.ticket.id, {
          title: formTitle.trim(),
          workflow: formLoop.trim() || null,
          priority: formPriority.trim() || 'normal',
          blocked_by: blockedArr,
          files: filesArr,
          gate_cmds: gateArr,
          briefing_md: formBriefing,
        });
      }
      setModal(null);
    } catch (err) {
      setFormError(err instanceof Error ? err.message : 'Failed to save ticket');
    }
  };

  const handleSyncClick = async () => {
    setSyncing(true);
    try {
      await onSync();
    } finally {
      setSyncing(false);
    }
  };

  const isTicketRunning = (t: TicketRecord) =>
    Boolean(
      t.active_loop_run_id &&
        runsById.get(t.active_loop_run_id)?.status === 'RUNNING',
    );

  const handleDropTicketToColumn = async (
    ticketId: string,
    colKey: 'in_progress' | 'ready_blocked' | 'backlog' | 'done',
  ) => {
    const ticket = ticketsById.get(ticketId);
    if (!ticket || isTicketRunning(ticket)) return;
    if (ticketBoardColumn(ticket.status) === colKey) return;

    if (colKey === 'in_progress') {
      if (isGeneralTab) {
        await onUpdateTicket(ticket.id, { status: 'needs_decision' });
      } else {
        setModal({ kind: 'launch_drop', ticket });
      }
      return;
    }

    const nextStatus: TicketStatus =
      colKey === 'ready_blocked'
        ? 'ready'
        : colKey === 'backlog'
          ? 'backlog'
          : 'done';
    await onUpdateTicket(ticket.id, { status: nextStatus });
  };

  const handleAddDependency = async (blockerId: string, blockedId: string) => {
    if (blockerId === blockedId) return;
    const target = ticketsById.get(blockedId);
    if (!target || target.blocked_by.includes(blockerId)) return;
    await onUpdateTicket(blockedId, {
      blocked_by: [...target.blocked_by, blockerId],
    });
  };

  const handleRemoveDependency = async (blockerId: string, blockedId: string) => {
    const target = ticketsById.get(blockedId);
    if (!target || !target.blocked_by.includes(blockerId)) return;
    await onUpdateTicket(blockedId, {
      blocked_by: target.blocked_by.filter((id) => id !== blockerId),
    });
  };

  const renderRightMeta = (t: TicketRecord) => {
    const unmet = unmetFor(t);
    if (unmet.length > 0 && !isCompleteStatus(t.status)) {
      return (
        <span className="shrink-0 font-mono text-[11px] text-amber-600 dark:text-amber-400">
          waiting {unmet.length}
        </span>
      );
    }
    const run = t.active_loop_run_id ? runsById.get(t.active_loop_run_id) : undefined;
    if (run && run.status === 'RUNNING') {
      return (
        <span className="shrink-0 font-mono text-[11px] text-blue-600 dark:text-blue-400">
          c{run.cycle}/{run.max_cycles} · {run.current_stage || 'init'}
        </span>
      );
    }
    if (t.last_verdict) {
      const cls =
        t.last_verdict === 'PASS'
          ? 'text-emerald-600 dark:text-emerald-400'
          : t.last_verdict === 'ESCALATE'
            ? 'text-amber-600 dark:text-amber-400'
            : 'text-red-600 dark:text-red-400';
      return <span className={`shrink-0 font-mono text-[11px] font-medium ${cls}`}>{t.last_verdict}</span>;
    }
    return (
      <span className="shrink-0 font-mono text-[11px] text-zinc-400 dark:text-zinc-500">
        {t.feature}
      </span>
    );
  };

  const renderStageProgress = (run: LoopRunRecord) => {
    const loopDef = loops.find((l) => l.name === run.workflow);
    const stageIds = loopDef?.stages.length
      ? loopDef.stages.map((s) => s.id)
      : Array.from(new Set(run.executions.map((e) => e.stage_id)));

    const statusTone =
      run.status === 'PASS'
        ? 'text-emerald-600 dark:text-emerald-400'
        : run.status === 'RUNNING'
          ? 'text-blue-600 dark:text-blue-400'
          : run.status === 'ESCALATE'
            ? 'text-amber-600 dark:text-amber-400'
            : 'text-red-600 dark:text-red-400';

    return (
      <div className="my-4 rounded-xl border border-zinc-200 bg-zinc-50/70 p-4 dark:border-zinc-800 dark:bg-[#0D1119]">
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 text-xs">
          <div className="flex items-center gap-2">
            <span className={`font-mono font-semibold ${statusTone}`}>{run.status}</span>
            <span className="text-zinc-300 dark:text-zinc-700">·</span>
            <span className="font-mono font-medium text-zinc-900 dark:text-zinc-100">
              {run.run_id}
            </span>
            <span className="text-zinc-300 dark:text-zinc-700">·</span>
            <span className="font-mono text-zinc-500 dark:text-zinc-400">
              Cycle {run.cycle}/{run.max_cycles}
            </span>
          </div>
          <button
            type="button"
            onClick={() => setModal({ kind: 'logs', run, activeLogIdx: 0 })}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2 py-1 text-xs font-medium text-blue-600 transition-colors hover:bg-blue-500/10 dark:text-blue-400"
          >
            <ScrollText className="h-3.5 w-3.5" />
            Raw logs ({run.logs.length})
          </button>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {stageIds.map((stId, idx) => {
            const exec = [...run.executions].reverse().find((e) => e.stage_id === stId);
            const isActive = run.status === 'RUNNING' && run.current_stage === stId;
            return (
              <React.Fragment key={stId}>
                <div
                  className={`inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium ${
                    isActive
                      ? 'border-blue-500/60 bg-blue-500/10 text-blue-700 dark:text-blue-300'
                      : exec?.outcome === 'PASS'
                        ? 'border-emerald-500/30 bg-white text-zinc-800 dark:bg-[#131823] dark:text-zinc-200'
                        : exec?.outcome === 'FAIL' || exec?.outcome === 'ERROR'
                          ? 'border-red-500/40 bg-red-500/10 text-red-700 dark:text-red-300'
                          : 'border-zinc-200 bg-white text-zinc-500 dark:border-zinc-800 dark:bg-[#131823] dark:text-zinc-400'
                  }`}
                >
                  {isActive ? (
                    <Loader2 className="h-3.5 w-3.5 animate-spin text-blue-500" />
                  ) : exec?.outcome === 'PASS' ? (
                    <CheckCircle2 className="h-3.5 w-3.5 text-emerald-500" />
                  ) : exec?.outcome === 'FAIL' || exec?.outcome === 'ERROR' ? (
                    <XCircle className="h-3.5 w-3.5 text-red-500" />
                  ) : (
                    <Circle className="h-3 w-3 text-zinc-400" />
                  )}
                  <span className="font-mono">{stId}</span>
                </div>
                {idx < stageIds.length - 1 && (
                  <ArrowRight className="h-3.5 w-3.5 text-zinc-400 dark:text-zinc-600" />
                )}
              </React.Fragment>
            );
          })}
        </div>
      </div>
    );
  };

  const renderDetailContent = (showCloseButton: boolean) => (
    <div className="flex h-full min-h-0 flex-col bg-white dark:bg-[#121620]">
      {/* Detail Header Bar */}
      <div className="flex items-center justify-between gap-2 border-b border-zinc-200/80 px-5 py-3 dark:border-zinc-800/80">
        <div className="flex min-w-0 items-center gap-2 text-xs text-zinc-500 dark:text-zinc-400">
          {selectedTicket ? (
            <>
              <span className="font-mono font-semibold text-zinc-900 dark:text-zinc-100">
                {selectedTicket.id}
              </span>
              {selectedTicket.source_path && (
                <>
                  <span>·</span>
                  <span className="truncate font-mono">{selectedTicket.source_path}</span>
                </>
              )}
            </>
          ) : selected?.kind === 'run' && selectedRun ? (
            <>
              <span className="font-mono font-semibold text-zinc-900 dark:text-zinc-100">
                {selectedRun.run_id}
              </span>
              <span>·</span>
              <span className="truncate font-mono">{selectedRun.branch}</span>
            </>
          ) : (
            <span>Details</span>
          )}
        </div>

        {showCloseButton && (
          <button
            type="button"
            onClick={() => onSelect(null)}
            className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-white/[0.06] dark:hover:text-zinc-200"
            aria-label="Close detail panel"
          >
            <X className="h-4 w-4" />
          </button>
        )}
      </div>

      {/* Scrollable Body */}
      <div className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
        {selectedTicket ? (
          <div className="max-w-3xl">
            <h2 className="font-display text-lg font-semibold leading-snug tracking-tight text-zinc-950 dark:text-zinc-50">
              {selectedTicket.title}
            </h2>

            {/* Quiet Unboxed Metadata Line (Zero-Pill) */}
            <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-zinc-500 dark:text-zinc-400">
              <span className="inline-flex items-center gap-1.5 font-medium">
                <StatusGlyph status={selectedTicket.status} />
                <span className={getTicketStatusMeta(selectedTicket.status).textClass}>
                  {getTicketStatusMeta(selectedTicket.status).label}
                </span>
              </span>
              <span aria-hidden="true">·</span>
              <span>
                Loop{' '}
                <span className="font-mono text-zinc-800 dark:text-zinc-200">
                  {selectedTicket.workflow || 'default'}
                </span>
              </span>
              <span aria-hidden="true">·</span>
              <span>
                Feature{' '}
                <span className="font-mono text-zinc-800 dark:text-zinc-200">
                  {selectedTicket.feature}
                </span>
              </span>
              {selectedTicket.priority && selectedTicket.priority !== 'normal' && (
                <>
                  <span aria-hidden="true">·</span>
                  <span className="font-medium text-amber-600 dark:text-amber-400">
                    Priority: {selectedTicket.priority}
                  </span>
                </>
              )}
            </div>

            {/* Action Strip */}
            <div className="mt-4 flex flex-wrap items-center gap-2 border-y border-zinc-200/80 py-3 dark:border-zinc-800/80">
              {!isGeneralTab &&
                (ticketLoopActive && selectedTicket.active_loop_run_id ? (
                  <button
                    type="button"
                    onClick={() => void onStopRun(selectedTicket.active_loop_run_id!)}
                    className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-red-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-red-700 whitespace-nowrap"
                  >
                    <Square className="h-3.5 w-3.5" />
                    Stop Loop
                  </button>
                ) : (
                  <button
                    type="button"
                    onClick={() => void onLaunchLoop(selectedTicket.id)}
                    className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-blue-700 whitespace-nowrap"
                  >
                    <Play className="h-3.5 w-3.5" />
                    Launch Loop
                  </button>
                ))}

              {!ticketLoopActive && (
                <select
                  aria-label="Change ticket status"
                  value={
                    MANUAL_STATUS_TARGETS.includes(selectedTicket.status)
                      ? selectedTicket.status
                      : ''
                  }
                  onChange={(e) => {
                    if (e.target.value) {
                      void onUpdateTicket(selectedTicket.id, {
                        status: e.target.value as TicketStatus,
                      });
                    }
                  }}
                  className="cursor-pointer rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 focus:border-blue-500 focus:outline-none dark:border-zinc-700 dark:bg-[#181D2A] dark:text-zinc-200"
                >
                  {!MANUAL_STATUS_TARGETS.includes(selectedTicket.status) && (
                    <option value="">Status: {selectedTicket.status}</option>
                  )}
                  {MANUAL_STATUS_TARGETS.map((st) => (
                    <option key={st} value={st}>
                      Status: {getTicketStatusMeta(st).label}
                    </option>
                  ))}
                </select>
              )}

              <button
                type="button"
                onClick={() => openEditModal(selectedTicket)}
                disabled={ticketLoopActive}
                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-zinc-200 px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 disabled:opacity-40 dark:border-zinc-700 dark:text-zinc-200 dark:hover:bg-white/[0.04] whitespace-nowrap"
              >
                <Pencil className="h-3.5 w-3.5" />
                Edit
              </button>

              {selectedRun && (
                <button
                  type="button"
                  onClick={() => setModal({ kind: 'logs', run: selectedRun, activeLogIdx: 0 })}
                  className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-zinc-200 px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-200 dark:hover:bg-white/[0.04] whitespace-nowrap"
                >
                  <ScrollText className="h-3.5 w-3.5" />
                  Logs
                </button>
              )}

              <button
                type="button"
                onClick={() => onAskSummarize(selectedTicket.id)}
                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-zinc-200 px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-200 dark:hover:bg-white/[0.04] whitespace-nowrap"
              >
                <Sparkles className="h-3.5 w-3.5" />
                Summarize
              </button>

              <button
                type="button"
                onClick={() => openDeleteModal(selectedTicket)}
                disabled={ticketLoopActive}
                className="ml-auto inline-flex cursor-pointer items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-xs font-medium text-red-600 transition-colors hover:bg-red-500/10 disabled:opacity-40 dark:text-red-400 whitespace-nowrap"
              >
                <Trash2 className="h-3.5 w-3.5" />
                Delete
              </button>
            </div>

            {/* Dependencies, Files, Gate Cmds */}
            {(selectedTicket.blocked_by.length > 0 ||
              selectedTicket.files.length > 0 ||
              selectedTicket.gate_cmds.length > 0) && (
              <div className="mt-4 space-y-2.5 text-xs">
                {selectedTicket.blocked_by.length > 0 && (
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="w-20 shrink-0 text-zinc-400 dark:text-zinc-500">
                      Depends on
                    </span>
                    <div className="flex flex-wrap items-center gap-2">
                      {selectedTicket.blocked_by.map((depId) => {
                        const dep = ticketsById.get(depId);
                        const done = dep ? isCompleteStatus(dep.status) : false;
                        return (
                          <button
                            key={depId}
                            type="button"
                            onClick={() => dep && onSelect({ kind: 'ticket', id: dep.id })}
                            className={`inline-flex cursor-pointer items-center gap-1 font-mono font-medium underline-offset-2 hover:underline ${
                              done
                                ? 'text-emerald-600 dark:text-emerald-400'
                                : 'text-amber-600 dark:text-amber-400'
                            }`}
                          >
                            {done ? (
                              <CheckCircle2 className="h-3 w-3" />
                            ) : (
                              <Clock className="h-3 w-3" />
                            )}
                            {depId}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}

                {selectedTicket.files.length > 0 && (
                  <div className="flex items-start gap-2">
                    <span className="w-20 shrink-0 text-zinc-400 dark:text-zinc-500">
                      Files
                    </span>
                    <div className="flex flex-wrap gap-x-2.5 gap-y-1 font-mono text-zinc-700 dark:text-zinc-300">
                      {selectedTicket.files.map((f) => (
                        <span key={f} className="inline-flex items-center gap-1">
                          <FileCode2 className="h-3 w-3 text-zinc-400" />
                          {f}
                        </span>
                      ))}
                    </div>
                  </div>
                )}

                {selectedTicket.gate_cmds.length > 0 && (
                  <div className="flex items-start gap-2">
                    <span className="w-20 shrink-0 text-zinc-400 dark:text-zinc-500">
                      Gate cmds
                    </span>
                    <div className="min-w-0 flex-1 space-y-1 font-mono text-[11.5px] text-zinc-700 dark:text-zinc-300">
                      {selectedTicket.gate_cmds.map((cmd, i) => (
                        <div
                          key={i}
                          className="truncate rounded bg-zinc-100 px-2 py-0.5 dark:bg-white/[0.04]"
                        >
                          $ {cmd}
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* Run Progress */}
            {selectedRun && renderStageProgress(selectedRun)}

            {/* Summary */}
            {selectedTicket.summary_md && (
              <div className="mt-5 rounded-xl border border-emerald-500/25 bg-emerald-500/[0.04] p-4">
                <div className="mb-2 font-display text-xs font-semibold text-emerald-700 dark:text-emerald-400">
                  Delivery Summary
                </div>
                <MarkdownView content={selectedTicket.summary_md} compact />
              </div>
            )}

            {/* Briefing */}
            <div className="mt-6">
              <div className="mb-2 font-display text-xs font-semibold text-zinc-400 dark:text-zinc-500">
                Briefing
              </div>
              <MarkdownView content={selectedTicket.briefing_md} />
            </div>
          </div>
        ) : selected?.kind === 'run' && selectedRun ? (
          <div className="max-w-3xl">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h2 className="font-display text-lg font-semibold text-zinc-950 dark:text-zinc-50">
                  {selectedRun.run_id}
                </h2>
                <p className="mt-0.5 text-xs text-zinc-500 dark:text-zinc-400">
                  Loop <span className="font-mono text-zinc-800 dark:text-zinc-200">{selectedRun.workflow}</span> ·{' '}
                  {selectedRun.input_md.split('\n')[0]}
                </p>
              </div>
              {selectedRun.status === 'RUNNING' && (
                <button
                  type="button"
                  onClick={() => void onStopRun(selectedRun.run_id)}
                  className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-red-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-red-700"
                >
                  <Square className="h-3.5 w-3.5" />
                  Stop Run
                </button>
              )}
            </div>

            {renderStageProgress(selectedRun)}

            <div className="mt-5">
              <div className="mb-2.5 font-display text-xs font-semibold text-zinc-400 dark:text-zinc-500">
                Stage Executions ({selectedRun.executions.length})
              </div>
              <div className="divide-y divide-zinc-200/80 rounded-xl border border-zinc-200/80 dark:divide-zinc-800/80 dark:border-zinc-800/80">
                {selectedRun.executions.map((ex, idx) => (
                  <div key={`${ex.stage_id}-${idx}`} className="px-4 py-3 text-xs">
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-2">
                        <span className="font-mono font-semibold text-zinc-900 dark:text-zinc-100">
                          {ex.stage_id}
                        </span>
                        <span className="text-zinc-400">·</span>
                        <span className="font-mono text-zinc-500 dark:text-zinc-400">
                          cycle {ex.cycle}
                        </span>
                      </div>
                      <span
                        className={`font-mono font-medium ${
                          ex.outcome === 'PASS'
                            ? 'text-emerald-600 dark:text-emerald-400'
                            : 'text-red-600 dark:text-red-400'
                        }`}
                      >
                        {ex.verdict || ex.outcome} · {formatDurationMs(ex.duration_ms)}
                      </span>
                    </div>
                    <p className="mt-1 text-zinc-600 dark:text-zinc-300">
                      {ex.error || ex.summary}
                    </p>
                  </div>
                ))}
              </div>
            </div>

            {selectedRun.report_md && (
              <div className="mt-6">
                <div className="mb-2 font-display text-xs font-semibold text-zinc-400 dark:text-zinc-500">
                  Loop Report
                </div>
                <MarkdownView content={selectedRun.report_md} />
              </div>
            )}
          </div>
        ) : (
          <div className="flex h-full flex-col items-center justify-center text-center">
            <p className="font-display text-sm font-medium text-zinc-700 dark:text-zinc-300">
              Select a ticket or run
            </p>
            <p className="mt-1 max-w-xs text-xs text-zinc-500 dark:text-zinc-400">
              Inspect dependencies, loop stage progress, raw logs, and Markdown briefings here.
            </p>
          </div>
        )}
      </div>
    </div>
  );

  const kanbanColumns: Array<{
    key: string;
    title: string;
    targetStatus: TicketStatus;
    items: TicketRecord[];
    accentClass: string;
  }> = [
    {
      key: 'in_progress',
      title: 'In Progress',
      targetStatus: 'running',
      items: grouped.inProgress,
      accentClass: 'text-blue-600 dark:text-blue-400',
    },
    {
      key: 'ready_blocked',
      title: 'Ready / Blocked',
      targetStatus: 'ready',
      items: grouped.readyBlocked,
      accentClass: 'text-sky-600 dark:text-sky-400',
    },
    {
      key: 'backlog',
      title: 'Backlog',
      targetStatus: 'backlog',
      items: grouped.backlog,
      accentClass: 'text-zinc-500 dark:text-zinc-400',
    },
    {
      key: 'done',
      title: 'Done',
      targetStatus: 'done',
      items: grouped.done,
      accentClass: 'text-emerald-600 dark:text-emerald-400',
    },
  ];

  return (
    <div className="flex h-full min-h-0 flex-col">
      {/* Unified Board Filter & View Switcher Toolbar */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200/80 bg-white px-5 py-2.5 dark:border-zinc-800/80 dark:bg-[#121620]">
        <div className="flex flex-wrap items-center gap-2">
          {/* Live Search */}
          <div className="relative">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-zinc-400" />
            <input
              type="text"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder="Filter tickets..."
              className="w-48 rounded-lg border border-zinc-200 bg-zinc-50 py-1.5 pr-7 pl-8 text-xs text-zinc-900 placeholder:text-zinc-400 focus:border-blue-500 focus:bg-white focus:outline-none sm:w-56 dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100 dark:placeholder:text-zinc-500 dark:focus:bg-[#0B0E14]"
            />
            {searchQuery && (
              <button
                type="button"
                onClick={() => setSearchQuery('')}
                className="absolute top-1/2 right-2 -translate-y-1/2 cursor-pointer text-zinc-400 hover:text-zinc-600"
              >
                <X className="h-3 w-3" />
              </button>
            )}
          </div>

          {/* Status Filter */}
          <select
            aria-label="Filter by status"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value)}
            className="cursor-pointer rounded-lg border border-zinc-200 bg-zinc-50 px-2.5 py-1.5 text-xs text-zinc-700 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-300"
          >
            <option value="all">All statuses</option>
            <option value="running">Running</option>
            <option value="ready">Ready</option>
            <option value="needs_decision">Needs Decision</option>
            <option value="failed">Failed</option>
            <option value="backlog">Backlog</option>
            <option value="done">Done</option>
          </select>

          {/* Feature Filter */}
          <select
            aria-label="Filter by feature"
            value={featureFilter}
            onChange={(e) => setFeatureFilter(e.target.value)}
            className="cursor-pointer rounded-lg border border-zinc-200 bg-zinc-50 px-2.5 py-1.5 text-xs text-zinc-700 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-300"
          >
            <option value="all">All features</option>
            {availableFeatures.map((f) => (
              <option key={f} value={f}>
                {f}
              </option>
            ))}
          </select>

          {/* Blocked Filter */}
          <button
            type="button"
            onClick={() => setOnlyBlocked((v) => !v)}
            className={`inline-flex cursor-pointer items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors whitespace-nowrap ${
              onlyBlocked
                ? 'border-amber-500/50 bg-amber-500/10 text-amber-700 dark:text-amber-300'
                : 'border-zinc-200 bg-zinc-50 text-zinc-600 hover:text-zinc-900 dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-400 dark:hover:text-zinc-200'
            }`}
          >
            <Filter className="h-3 w-3" />
            Blocked
          </button>

          {hasFilters && (
            <button
              type="button"
              onClick={clearFilters}
              className="cursor-pointer px-1.5 text-xs font-medium text-blue-600 hover:underline dark:text-blue-400"
            >
              Reset ({filteredTickets.length}/{projectTickets.length})
            </button>
          )}
        </div>

        {/* View Switcher (List | Kanban | DAG) + Sync */}
        <div className="flex items-center gap-2">
          <div className="inline-flex items-center rounded-lg border border-zinc-200 bg-zinc-100/80 p-0.5 dark:border-zinc-800 dark:bg-[#0B0E14]">
            {(
              [
                ['list', 'List', LayoutList],
                ['kanban', 'Kanban', Kanban],
                ['dag', 'DAG', Network],
              ] as const
            ).map(([mode, label, Icon]) => {
              const active = viewMode === mode;
              return (
                <button
                  key={mode}
                  type="button"
                  onClick={() => onChangeViewMode(mode)}
                  className={`inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium transition-colors whitespace-nowrap ${
                    active
                      ? 'bg-white text-zinc-950 shadow-xs dark:bg-[#1B2232] dark:text-zinc-50'
                      : 'text-zinc-500 hover:text-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100'
                  }`}
                >
                  <Icon className="h-3.5 w-3.5" />
                  {label}
                </button>
              );
            })}
          </div>

          <button
            type="button"
            onClick={() => void handleSyncClick()}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-zinc-200 px-2.5 py-1.5 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-50 hover:text-zinc-900 dark:border-zinc-800 dark:text-zinc-300 dark:hover:bg-white/[0.04] whitespace-nowrap"
            title="Sync tickets from .loops/tickets/ (R)"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${syncing ? 'animate-spin' : ''}`} />
            Sync
          </button>
        </div>
      </div>

      {/* Main Board Content Area */}
      <div className="flex min-h-0 flex-1 overflow-hidden">
        {/* MODE 1: GROUPED LIST (Master-Detail) */}
        {viewMode === 'list' && (
          <>
            <div className="flex min-h-0 w-full flex-col border-r border-zinc-200/80 bg-[#F8F9FB] md:w-[44%] lg:w-[42%] dark:border-zinc-800/80 dark:bg-[#0B0E14]">
              {cycles.length > 0 && (
                <div className="flex items-center gap-2 border-b border-amber-500/30 bg-amber-500/10 px-4 py-2 text-xs text-amber-700 dark:text-amber-300">
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span className="truncate">
                    Cycle detected: <span className="font-mono">{cycles[0].join(' → ')}</span>
                  </span>
                </div>
              )}

              <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
                {(
                  [
                    { key: 'in_progress', label: 'In Progress', items: grouped.inProgress, collapsible: false },
                    { key: 'ready_blocked', label: 'Ready / Blocked', items: grouped.readyBlocked, collapsible: false },
                    { key: 'backlog', label: 'Backlog', items: grouped.backlog, collapsible: false },
                    { key: 'done', label: 'Done', items: grouped.done, collapsible: true },
                  ] as const
                ).map((group) => {
                  const isDropTarget =
                    dropColumnKey === `list-${group.key}` && draggingTicketId !== null;
                  if (group.items.length === 0 && !group.collapsible && !draggingTicketId) {
                    return null;
                  }
                  const collapsed = group.collapsible && doneCollapsed && !hasFilters && !isDropTarget;
                  return (
                    <div
                      key={group.label}
                      onDragOver={(e) => {
                        if (!draggingTicketId) return;
                        e.preventDefault();
                        e.dataTransfer.dropEffect = 'move';
                        if (dropColumnKey !== `list-${group.key}`) {
                          setDropColumnKey(`list-${group.key}`);
                        }
                      }}
                      onDragLeave={() => {
                        if (dropColumnKey === `list-${group.key}`) {
                          setDropColumnKey(null);
                        }
                      }}
                      onDrop={(e) => {
                        e.preventDefault();
                        const ticketId =
                          draggingTicketId || e.dataTransfer.getData('text/plain');
                        setDraggingTicketId(null);
                        setDropColumnKey(null);
                        if (ticketId) {
                          void handleDropTicketToColumn(ticketId, group.key);
                        }
                      }}
                      className={`mb-4 rounded-lg transition-colors last:mb-0 ${
                        isDropTarget ? 'bg-blue-500/[0.06] ring-1 ring-blue-500/40 p-1' : ''
                      }`}
                    >
                      <button
                        type="button"
                        onClick={() => group.collapsible && onToggleDone()}
                        className={`mb-1 flex w-full items-center justify-between px-2 py-1 text-xs font-medium text-zinc-500 dark:text-zinc-400 ${
                          group.collapsible
                            ? 'cursor-pointer hover:text-zinc-800 dark:hover:text-zinc-200'
                            : 'cursor-default'
                        }`}
                      >
                        <span className="flex items-center gap-1.5 font-display">
                          {group.collapsible &&
                            (collapsed ? (
                              <ChevronRight className="h-3.5 w-3.5" />
                            ) : (
                              <ChevronDown className="h-3.5 w-3.5" />
                            ))}
                          {group.label}
                          <span className="font-mono text-[11px] text-zinc-400 dark:text-zinc-500">
                            {group.items.length}
                          </span>
                        </span>
                      </button>

                      {!collapsed && (
                        <div className="space-y-0.5">
                          {group.items.map((t) => {
                            const isSel = selected?.kind === 'ticket' && selected.id === t.id;
                            const running = isTicketRunning(t);
                            const isDragging = draggingTicketId === t.id;
                            return (
                              <button
                                key={t.id}
                                type="button"
                                draggable={!running}
                                onDragStart={(e) => {
                                  if (running) return;
                                  setDraggingTicketId(t.id);
                                  e.dataTransfer.effectAllowed = 'move';
                                  e.dataTransfer.setData('text/plain', t.id);
                                }}
                                onDragEnd={() => {
                                  setDraggingTicketId(null);
                                  setDropColumnKey(null);
                                }}
                                onClick={() => onSelect({ kind: 'ticket', id: t.id })}
                                className={`flex w-full cursor-pointer items-center gap-2 rounded-lg px-2 py-2 text-left transition-colors ${
                                  isDragging ? 'opacity-40' : ''
                                } ${
                                  isSel
                                    ? 'bg-white text-zinc-950 ring-1 ring-zinc-200 dark:bg-[#171C28] dark:text-zinc-50 dark:ring-zinc-700/80'
                                    : 'text-zinc-700 hover:bg-white/70 dark:text-zinc-300 dark:hover:bg-white/[0.03]'
                                }`}
                              >
                                <GripVertical
                                  className={`h-3.5 w-3.5 shrink-0 text-zinc-300 dark:text-zinc-600 ${
                                    running ? 'opacity-25' : 'cursor-grab active:cursor-grabbing'
                                  }`}
                                />
                                <StatusGlyph status={t.status} className="h-3.5 w-3.5 shrink-0" />
                                <span className="shrink-0 font-mono text-xs font-medium text-zinc-500 dark:text-zinc-400">
                                  {t.id}
                                </span>
                                <span className="min-w-0 flex-1 truncate text-[13.5px] font-medium">
                                  {t.title}
                                </span>
                                {renderRightMeta(t)}
                              </button>
                            );
                          })}
                        </div>
                      )}
                    </div>
                  );
                })}

                {/* Runs without ticket (General tab only) */}
                {isGeneralTab && standaloneRuns.length > 0 && (
                  <div className="mt-5 border-t border-zinc-200/80 pt-3 dark:border-zinc-800/80">
                    <div className="mb-1.5 px-2 font-display text-xs font-medium text-zinc-500 dark:text-zinc-400">
                      Runs without ticket{' '}
                      <span className="font-mono text-[11px] text-zinc-400">
                        {standaloneRuns.length}
                      </span>
                    </div>
                    <div className="space-y-0.5">
                      {standaloneRuns.map((run) => {
                        const isSel = selected?.kind === 'run' && selected.runId === run.run_id;
                        return (
                          <button
                            key={run.run_id}
                            type="button"
                            onClick={() => onSelect({ kind: 'run', runId: run.run_id })}
                            className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left transition-colors ${
                              isSel
                                ? 'bg-white text-zinc-950 ring-1 ring-zinc-200 dark:bg-[#171C28] dark:text-zinc-50 dark:ring-zinc-700/80'
                                : 'text-zinc-700 hover:bg-white/70 dark:text-zinc-300 dark:hover:bg-white/[0.03]'
                            }`}
                          >
                            <div className="min-w-0">
                              <div className="truncate font-mono text-xs font-semibold">
                                {run.run_id}
                              </div>
                              <div className="truncate text-xs text-zinc-500 dark:text-zinc-400">
                                {run.workflow}
                              </div>
                            </div>
                            <span
                              className={`shrink-0 font-mono text-[11px] font-medium ${
                                run.status === 'PASS'
                                  ? 'text-emerald-600 dark:text-emerald-400'
                                  : run.status === 'RUNNING'
                                    ? 'text-blue-600 dark:text-blue-400'
                                    : 'text-red-600 dark:text-red-400'
                              }`}
                            >
                              {run.status}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}

                {filteredTickets.length === 0 && (!isGeneralTab || standaloneRuns.length === 0) && (
                  <div className="flex flex-col items-center justify-center px-4 py-14 text-center">
                    <p className="text-sm font-medium text-zinc-700 dark:text-zinc-300">
                      {hasFilters ? 'No tickets match your filters' : 'No tickets yet'}
                    </p>
                    <p className="mt-1 text-xs text-zinc-500 dark:text-zinc-400">
                      {hasFilters
                        ? 'Try clearing search or filter criteria.'
                        : 'Create a new ticket or sync from .loops/tickets/.'}
                    </p>
                    {hasFilters && (
                      <button
                        type="button"
                        onClick={clearFilters}
                        className="mt-3 cursor-pointer rounded-lg border border-zinc-200 px-3 py-1.5 text-xs font-medium text-zinc-700 hover:bg-zinc-100 dark:border-zinc-700 dark:text-zinc-200 dark:hover:bg-white/[0.06]"
                      >
                        Clear filters
                      </button>
                    )}
                  </div>
                )}
              </div>
            </div>

            <div className="hidden min-h-0 flex-1 md:block">
              {renderDetailContent(false)}
            </div>
          </>
        )}

        {/* MODE 2: KANBAN COLUMNS */}
        {viewMode === 'kanban' && (
          <div className="flex min-h-0 flex-1 overflow-hidden">
            <div className="flex min-h-0 flex-1 gap-4 overflow-x-auto bg-[#F4F6F9] p-4 dark:bg-[#090C11]">
              {kanbanColumns.map((col) => {
                const colKey = col.key as 'in_progress' | 'ready_blocked' | 'backlog' | 'done';
                const isDropTarget =
                  dropColumnKey === `kanban-${colKey}` && draggingTicketId !== null;
                return (
                  <div
                    key={col.key}
                    onDragOver={(e) => {
                      if (!draggingTicketId) return;
                      e.preventDefault();
                      e.dataTransfer.dropEffect = 'move';
                      if (dropColumnKey !== `kanban-${colKey}`) {
                        setDropColumnKey(`kanban-${colKey}`);
                      }
                    }}
                    onDragLeave={(e) => {
                      if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                        if (dropColumnKey === `kanban-${colKey}`) {
                          setDropColumnKey(null);
                        }
                      }
                    }}
                    onDrop={(e) => {
                      e.preventDefault();
                      const ticketId =
                        draggingTicketId || e.dataTransfer.getData('text/plain');
                      setDraggingTicketId(null);
                      setDropColumnKey(null);
                      if (ticketId) {
                        void handleDropTicketToColumn(ticketId, colKey);
                      }
                    }}
                    className={`flex min-h-0 w-72 shrink-0 flex-col rounded-xl border transition-colors ${
                      isDropTarget
                        ? 'border-blue-500 bg-blue-500/[0.04] ring-1 ring-blue-500/35 dark:border-blue-400 dark:bg-blue-500/[0.07]'
                        : 'border-zinc-200/80 bg-[#F8F9FB] dark:border-zinc-800/80 dark:bg-[#0E121B]'
                    }`}
                  >
                    <div className="flex items-center justify-between border-b border-zinc-200/80 px-3.5 py-2.5 dark:border-zinc-800/80">
                      <span className={`font-display text-xs font-semibold ${col.accentClass}`}>
                        {col.title}
                      </span>
                      <span className="font-mono text-xs text-zinc-400 tabular-nums dark:text-zinc-500">
                        {col.items.length}
                      </span>
                    </div>

                    <div className="min-h-0 flex-1 space-y-2 overflow-y-auto p-2.5">
                      {col.items.map((t) => {
                        const isSel = selected?.kind === 'ticket' && selected.id === t.id;
                        const unmet = unmetFor(t);
                        const running = isTicketRunning(t);
                        const isDragging = draggingTicketId === t.id;
                        return (
                          <button
                            key={t.id}
                            type="button"
                            draggable={!running}
                            onDragStart={(e) => {
                              if (running) return;
                              setDraggingTicketId(t.id);
                              e.dataTransfer.effectAllowed = 'move';
                              e.dataTransfer.setData('text/plain', t.id);
                            }}
                            onDragEnd={() => {
                              setDraggingTicketId(null);
                              setDropColumnKey(null);
                            }}
                            onClick={() => onSelect({ kind: 'ticket', id: t.id })}
                            className={`block w-full rounded-lg border p-3 text-left transition-all ${
                              running ? 'cursor-pointer' : 'cursor-grab active:cursor-grabbing'
                            } ${isDragging ? 'opacity-40' : ''} ${
                              isSel
                                ? 'border-blue-500 bg-white dark:border-blue-400 dark:bg-[#171E2E]'
                                : 'border-zinc-200/90 bg-white hover:border-zinc-300 dark:border-zinc-800 dark:bg-[#121620] dark:hover:border-zinc-700'
                            }`}
                          >
                            <div className="flex items-start justify-between gap-2">
                              <span className="line-clamp-2 text-[13.5px] font-medium leading-snug text-zinc-900 dark:text-zinc-100">
                                {t.title}
                              </span>
                              <StatusGlyph status={t.status} className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                            </div>
                            <div className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[11px] text-zinc-500 dark:text-zinc-400">
                              <span>{t.id}</span>
                              <span>·</span>
                              <span>{t.feature}</span>
                              {unmet.length > 0 && !isCompleteStatus(t.status) && (
                                <>
                                  <span>·</span>
                                  <span className="text-amber-600 dark:text-amber-400">
                                    blocked ({unmet.length})
                                  </span>
                                </>
                              )}
                            </div>
                          </button>
                        );
                      })}
                      {col.items.length === 0 && (
                        <div className="py-6 text-center text-xs text-zinc-400 dark:text-zinc-600">
                          {isDropTarget ? 'Drop ticket here' : 'Empty'}
                        </div>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>

            {selected && (
              <div className="w-full max-w-[480px] shrink-0 border-l border-zinc-200/80 dark:border-zinc-800/80">
                {renderDetailContent(true)}
              </div>
            )}
          </div>
        )}

        {/* MODE 3: INTERACTIVE DEPENDENCY DAG */}
        {viewMode === 'dag' && (
          <div className="flex min-h-0 flex-1 overflow-hidden">
            <div className="min-h-0 flex-1">
              <TicketDagView
                tickets={filteredTickets}
                selectedTicketId={selectedTicket?.id ?? null}
                cycles={cycles}
                onSelectTicket={(id) => onSelect({ kind: 'ticket', id })}
                onAddDependency={handleAddDependency}
                onRemoveDependency={handleRemoveDependency}
              />
            </div>

            {selected && (
              <div className="w-full max-w-[460px] shrink-0 border-l border-zinc-200/80 dark:border-zinc-800/80">
                {renderDetailContent(true)}
              </div>
            )}
          </div>
        )}
      </div>

      {/* Modals: New / Edit Ticket */}
      {(modal?.kind === 'new' || modal?.kind === 'edit') && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setModal(null)}
        >
          <form
            onSubmit={handleSaveTicketForm}
            className="w-full max-w-xl rounded-xl border border-zinc-200 bg-white p-6 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="mb-4 flex items-center justify-between border-b border-zinc-200 pb-3 dark:border-zinc-800">
              <h3 className="font-display text-base font-semibold text-zinc-950 dark:text-zinc-50">
                {modal.kind === 'new' ? 'New Ticket' : `Edit ${modal.ticket.id}`}
              </h3>
              <button
                type="button"
                onClick={() => setModal(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            {formError && (
              <div className="mb-3 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-xs text-red-600 dark:text-red-400">
                {formError}
              </div>
            )}

            <div className="space-y-3 text-xs">
              <div>
                <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                  Title
                </label>
                <input
                  type="text"
                  value={formTitle}
                  onChange={(e) => setFormTitle(e.target.value)}
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 text-sm text-zinc-900 focus:border-blue-500 focus:bg-white focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                  autoFocus
                />
              </div>

              <div className="grid grid-cols-2 gap-3">
                <div>
                  <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                    Feature {modal.kind === 'edit' ? '(read-only)' : ''}
                  </label>
                  <input
                    type="text"
                    value={formFeature}
                    onChange={(e) => setFormFeature(e.target.value)}
                    disabled={modal.kind === 'edit'}
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none disabled:opacity-50 dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                </div>
                <div>
                  <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                    Loop
                  </label>
                  <select
                    value={formLoop}
                    onChange={(e) => setFormLoop(e.target.value)}
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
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
                <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                  Blocked by (comma-separated ticket IDs)
                </label>
                <input
                  type="text"
                  value={formBlockedBy}
                  onChange={(e) => setFormBlockedBy(e.target.value)}
                  placeholder="e.g. ux/01, general/t-67239"
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                />
              </div>

              {modal.kind === 'edit' && (
                <div className="grid grid-cols-2 gap-3">
                  <div>
                    <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                      Priority
                    </label>
                    <input
                      type="text"
                      value={formPriority}
                      onChange={(e) => setFormPriority(e.target.value)}
                      className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                    />
                  </div>
                  <div>
                    <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                      Files (comma-separated)
                    </label>
                    <input
                      type="text"
                      value={formFiles}
                      onChange={(e) => setFormFiles(e.target.value)}
                      className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                    />
                  </div>
                </div>
              )}

              {modal.kind === 'edit' && (
                <div>
                  <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                    Gate commands (separated by ;)
                  </label>
                  <input
                    type="text"
                    value={formGateCmds}
                    onChange={(e) => setFormGateCmds(e.target.value)}
                    className="w-full rounded-lg border border-zinc-200 bg-zinc-50 px-3 py-2 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                  />
                </div>
              )}

              <div>
                <label className="mb-1 block font-medium text-zinc-600 dark:text-zinc-400">
                  Briefing (Markdown)
                </label>
                <textarea
                  rows={6}
                  value={formBriefing}
                  onChange={(e) => setFormBriefing(e.target.value)}
                  className="w-full rounded-lg border border-zinc-200 bg-zinc-50 p-3 font-mono text-xs text-zinc-900 focus:border-blue-500 focus:outline-none dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-100"
                />
              </div>
            </div>

            <div className="mt-5 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setModal(null)}
                className="cursor-pointer rounded-lg border border-zinc-200 px-4 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-white/[0.04]"
              >
                Cancel
              </button>
              <button
                type="submit"
                className="cursor-pointer rounded-lg bg-blue-600 px-4 py-2 text-xs font-medium text-white hover:bg-blue-700"
              >
                Save Ticket
              </button>
            </div>
          </form>
        </div>
      )}

      {/* Status Picker Modal (for 's' shortcut) */}
      {modal?.kind === 'status' && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setModal(null)}
        >
          <div
            className="w-full max-w-sm rounded-xl border border-zinc-200 bg-white p-5 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <h3 className="mb-3 font-display text-sm font-semibold text-zinc-950 dark:text-zinc-50">
              Change Status — <span className="font-mono">{modal.ticket.id}</span>
            </h3>
            <div className="space-y-1">
              {MANUAL_STATUS_TARGETS.map((st) => {
                const isCurrent = modal.ticket.status === st;
                return (
                  <button
                    key={st}
                    type="button"
                    onClick={async () => {
                      await onUpdateTicket(modal.ticket.id, { status: st });
                      setModal(null);
                    }}
                    className={`flex w-full cursor-pointer items-center justify-between rounded-lg px-3 py-2 text-sm transition-colors ${
                      isCurrent
                        ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                        : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                    }`}
                  >
                    <span className="flex items-center gap-2">
                      <StatusGlyph status={st} />
                      {getTicketStatusMeta(st).label}
                    </span>
                    {isCurrent && <span className="text-xs opacity-60">Current</span>}
                  </button>
                );
              })}
            </div>
          </div>
        </div>
      )}

      {/* Raw Logs Modal */}
      {modal?.kind === 'logs' && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setModal(null)}
        >
          <div
            className="flex h-[75vh] w-full max-w-3xl flex-col rounded-xl border border-zinc-200 bg-white p-5 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="mb-3 flex items-center justify-between border-b border-zinc-200 pb-3 dark:border-zinc-800">
              <div>
                <h3 className="font-display text-sm font-semibold text-zinc-950 dark:text-zinc-50">
                  Raw Run Logs — <span className="font-mono">{modal.run.run_id}</span>
                </h3>
                <p className="text-xs text-zinc-500 dark:text-zinc-400">
                  {modal.run.logs.length} log file(s)
                </p>
              </div>
              <button
                type="button"
                onClick={() => setModal(null)}
                className="cursor-pointer rounded-md p-1 text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
              >
                <X className="h-4 w-4" />
              </button>
            </div>

            <div className="mb-3 flex flex-wrap gap-1.5">
              {modal.run.logs.map((entry, idx) => (
                <button
                  key={entry.file}
                  type="button"
                  onClick={() => setModal({ ...modal, activeLogIdx: idx })}
                  className={`cursor-pointer rounded-md px-2.5 py-1 font-mono text-xs transition-colors ${
                    idx === modal.activeLogIdx
                      ? 'bg-blue-600 text-white'
                      : 'bg-zinc-100 text-zinc-600 hover:bg-zinc-200 dark:bg-white/[0.05] dark:text-zinc-300'
                  }`}
                >
                  {entry.file}
                </button>
              ))}
            </div>

            <pre className="min-h-0 flex-1 overflow-auto rounded-lg border border-zinc-200 bg-zinc-50 p-4 font-mono text-xs leading-relaxed text-zinc-800 whitespace-pre-wrap dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-200">
              {modal.run.logs[modal.activeLogIdx]?.content || '(empty log)'}
            </pre>
          </div>
        </div>
      )}

      {/* Delete Confirmation Modal */}
      {modal?.kind === 'delete' && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setModal(null)}
        >
          <div
            className="w-full max-w-md rounded-xl border border-zinc-200 bg-white p-6 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <h3 className="font-display text-base font-semibold text-zinc-950 dark:text-zinc-50">
              Delete ticket <span className="font-mono">{modal.ticket.id}</span>?
            </h3>
            <p className="mt-1.5 text-sm text-zinc-600 dark:text-zinc-400">
              {modal.ticket.title}
            </p>
            {modal.dependents > 0 && (
              <div className="mt-3 flex items-center gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
                <AlertTriangle className="h-4 w-4 shrink-0" />
                {modal.dependents} other ticket(s) currently depend on this ticket.
              </div>
            )}
            <div className="mt-5 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setModal(null)}
                className="cursor-pointer rounded-lg border border-zinc-200 px-4 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={async () => {
                  await onDeleteTicket(modal.ticket.id);
                  setModal(null);
                }}
                className="cursor-pointer rounded-lg bg-red-600 px-4 py-2 text-xs font-medium text-white hover:bg-red-700"
              >
                Delete Ticket
              </button>
            </div>
          </div>
        </div>
      )}
      {/* Launch Loop Confirmation Modal (when dropped into In Progress) */}
      {modal?.kind === 'launch_drop' && (
        <div
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
          onClick={() => setModal(null)}
        >
          <div
            className="w-full max-w-md rounded-xl border border-zinc-200 bg-white p-6 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
            onClick={(e) => e.stopPropagation()}
          >
            <h3 className="font-display text-base font-semibold text-zinc-950 dark:text-zinc-50">
              Move <span className="font-mono text-blue-500">{modal.ticket.id}</span> to In Progress?
            </h3>
            <p className="mt-1.5 text-sm text-zinc-600 dark:text-zinc-400">
              {modal.ticket.title}
            </p>
            <p className="mt-2 text-xs text-zinc-500 dark:text-zinc-400">
              Launch its configured loop{' '}
              <span className="font-mono font-medium text-zinc-800 dark:text-zinc-200">
                {modal.ticket.workflow || 'planner-worker-reviewer'}
              </span>{' '}
              now, or mark it as Needs Decision without running an agent.
            </p>
            <div className="mt-5 flex flex-wrap justify-end gap-2">
              <button
                type="button"
                onClick={() => setModal(null)}
                className="cursor-pointer rounded-lg border border-zinc-200 px-3.5 py-2 text-xs font-medium text-zinc-600 hover:bg-zinc-50 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-zinc-800"
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={async () => {
                  const id = modal.ticket.id;
                  setModal(null);
                  await onUpdateTicket(id, { status: 'needs_decision' });
                }}
                className="cursor-pointer rounded-lg border border-amber-500/40 bg-amber-500/10 px-3.5 py-2 text-xs font-medium text-amber-700 hover:bg-amber-500/20 dark:text-amber-300"
              >
                Mark Needs Decision
              </button>
              <button
                type="button"
                onClick={async () => {
                  const id = modal.ticket.id;
                  setModal(null);
                  await onLaunchLoop(id);
                }}
                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-blue-600 px-3.5 py-2 text-xs font-medium text-white hover:bg-blue-500"
              >
                <Play className="h-3.5 w-3.5" />
                Launch Loop
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
