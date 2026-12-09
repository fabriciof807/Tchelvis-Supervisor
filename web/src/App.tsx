import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Blocks,
  ChevronRight,
  FolderGit2,
  GitBranch,
  Inbox,
  Keyboard,
  LayoutList,
  Loader2,
  Menu,
  MessageSquare,
  Moon,
  Plus,
  Repeat,
  Search,
  Sun,
  Workflow,
  X,
} from 'lucide-react';
import { tchelvisApi } from './api';
import { AssistantTab } from './components/AssistantTab';
import { BoardTab, type SelectedBoardItem } from './components/BoardTab';
import {
  CommandPalette,
  type BoardViewMode,
  type NavSection,
} from './components/CommandPalette';
import { KeysModal } from './components/KeysModal';
import { WorkflowsTab } from './components/WorkflowsTab';
import type { ColorMode } from './themes';
import type {
  GateTemplateDef,
  LoopDef,
  TicketRecord,
  WorkflowDef,
  WorkspaceState,
} from './types';

function readInitialColorMode(): ColorMode {
  if (typeof window === 'undefined') return 'dark';
  const stored = window.localStorage.getItem('tchelvis-theme');
  return stored === 'light' ? 'light' : 'dark';
}

function sectionTitle(section: NavSection): string {
  switch (section) {
    case 'board':
      return 'Board & Runs';
    case 'workflows':
      return 'Workflows';
    case 'loops':
      return 'Loops';
    case 'blocks':
      return 'Blocks';
    case 'assistant':
      return 'Assistant';
  }
}

export function App() {
  const [state, setState] = useState<WorkspaceState | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [colorMode, setColorMode] = useState<ColorMode>(readInitialColorMode);
  const [section, setSection] = useState<NavSection>('board');
  const [boardView, setBoardView] = useState<BoardViewMode>('list');
  const [activeProjectKey, setActiveProjectKey] = useState<string>('');
  const [selectedBoard, setSelectedBoard] = useState<SelectedBoardItem>(null);
  const [selectedWorkflowName, setSelectedWorkflowName] = useState<string>('');
  const [selectedLoopName, setSelectedLoopName] = useState<string>('');
  const [doneCollapsed, setDoneCollapsed] = useState<boolean>(true);
  const [showKeys, setShowKeys] = useState<boolean>(false);
  const [showPalette, setShowPalette] = useState<boolean>(false);
  const [mobileNavOpen, setMobileNavOpen] = useState<boolean>(false);
  const [toast, setToast] = useState<{ text: string; isError?: boolean; seq: number } | null>(
    null,
  );
  const [boardModalSignal, setBoardModalSignal] = useState<{
    type: 'new' | 'edit' | 'status' | 'logs' | 'delete';
    seq: number;
  } | null>(null);
  const [wfNewSignal, setWfNewSignal] = useState<{
    kind: 'workflow' | 'loop';
    seq: number;
  } | null>(null);
  const [assistantSignal, setAssistantSignal] = useState<{
    mode: 'focus' | 'plan';
    seq: number;
  } | null>(null);

  const toastTimerRef = useRef<number | null>(null);
  const seqRef = useRef(0);
  const nextSeq = () => {
    seqRef.current += 1;
    return seqRef.current;
  };

  // Sync Tailwind dark class + localStorage
  useEffect(() => {
    document.documentElement.classList.toggle('dark', colorMode === 'dark');
    window.localStorage.setItem('tchelvis-theme', colorMode);
  }, [colorMode]);

  const toggleColorMode = useCallback(() => {
    setColorMode((prev) => (prev === 'dark' ? 'light' : 'dark'));
  }, []);

  const showToast = useCallback((text: string, isError = false) => {
    if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
    setToast({ text, isError, seq: nextSeq() });
    toastTimerRef.current = window.setTimeout(() => {
      setToast(null);
    }, 5000);
  }, []);

  const applyWorkspaceState = useCallback((next: WorkspaceState) => {
    setState(next);
    setActiveProjectKey((prev) => prev || next.projects[0]?.key || next.repo_root);
    setSelectedWorkflowName((prev) => prev || next.workflows[0]?.name || '');
    setSelectedLoopName((prev) => prev || next.loops[0]?.name || '');
    setSelectedBoard((prev) => {
      if (prev) return prev;
      const firstActive = next.tickets.find(
        (t) =>
          t.repo_root === next.repo_root &&
          t.status !== 'done' &&
          t.status !== 'merged' &&
          t.status !== 'cancelled',
      );
      if (firstActive) return { kind: 'ticket', id: firstActive.id };
      if (next.tickets[0]) return { kind: 'ticket', id: next.tickets[0].id };
      return null;
    });
  }, []);

  const fetchState = useCallback(async () => {
    try {
      const data = await tchelvisApi.getState();
      applyWorkspaceState(data);
      setLoadError(null);
    } catch (err) {
      setLoadError(err instanceof Error ? err.message : 'Failed to load workspace state');
    }
  }, [applyWorkspaceState]);

  useEffect(() => {
    void fetchState();
  }, [fetchState]);

  // Poll every 1200ms while any loop run or workflow run is actively running
  const hasRunning = useMemo(() => {
    if (!state) return false;
    return (
      state.loop_runs.some((r) => r.status === 'RUNNING') ||
      state.workflows.some((w) => w.run_state?.status === 'Running')
    );
  }, [state]);

  const runningLoopCount = useMemo(
    () => (state ? state.loop_runs.filter((r) => r.status === 'RUNNING').length : 0),
    [state],
  );

  const runningWorkflowCount = useMemo(
    () => (state ? state.workflows.filter((w) => w.run_state?.status === 'Running').length : 0),
    [state],
  );

  useEffect(() => {
    if (!hasRunning) return;
    const id = window.setInterval(() => {
      void fetchState();
    }, 1200);
    return () => window.clearInterval(id);
  }, [hasRunning, fetchState]);

  // API Action Handlers
  const handleSync = useCallback(async () => {
    try {
      const res = await tchelvisApi.syncTickets();
      applyWorkspaceState(res.state);
      showToast(res.message);
    } catch (err) {
      showToast(err instanceof Error ? err.message : 'Sync failed', true);
    }
  }, [applyWorkspaceState, showToast]);

  const handleCreateTicket = useCallback(
    async (payload: {
      title: string;
      feature: string;
      workflow: string;
      blocked_by: string[];
      briefing_md: string;
      is_general: boolean;
    }) => {
      try {
        const res = await tchelvisApi.createTicket(payload);
        applyWorkspaceState(res.state);
        setSelectedBoard({ kind: 'ticket', id: res.ticket.id });
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Create ticket failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleUpdateTicket = useCallback(
    async (id: string, patch: Partial<TicketRecord>) => {
      try {
        const res = await tchelvisApi.updateTicket(id, patch);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Update ticket failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleDeleteTicket = useCallback(
    async (id: string) => {
      try {
        const res = await tchelvisApi.deleteTicket(id);
        applyWorkspaceState(res.state);
        setSelectedBoard((prev) =>
          prev?.kind === 'ticket' && prev.id === id ? null : prev,
        );
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Delete ticket failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleLaunchTicketLoop = useCallback(
    async (ticketId: string) => {
      try {
        const res = await tchelvisApi.launchLoop({ ticket_id: ticketId });
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Launch loop failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleStopRun = useCallback(
    async (runId: string) => {
      try {
        const res = await tchelvisApi.stopRun(runId);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Stop run failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleCreateLoop = useCallback(
    async (name: string, description: string) => {
      try {
        const res = await tchelvisApi.createLoop(name, description);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Create loop failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleUpdateLoop = useCallback(
    async (name: string, patch: Partial<LoopDef>) => {
      try {
        const res = await tchelvisApi.updateLoop(name, patch);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Update loop failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleRunAdHocLoop = useCallback(
    async (loopName: string, prompt: string) => {
      try {
        const res = await tchelvisApi.launchLoop({ loop_name: loopName, prompt });
        applyWorkspaceState(res.state);
        showToast(res.message);
        setSection('board');
        setActiveProjectKey('__general__');
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Run loop failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleCreateWorkflow = useCallback(
    async (name: string, description: string) => {
      try {
        const res = await tchelvisApi.createWorkflow(name, description);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Create workflow failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleUpdateWorkflow = useCallback(
    async (name: string, patch: Partial<WorkflowDef>) => {
      try {
        const res = await tchelvisApi.updateWorkflow(name, patch);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Update workflow failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleRunWorkflow = useCallback(
    async (name: string) => {
      try {
        const res = await tchelvisApi.runWorkflow(name);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Run workflow failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleControlWorkflow = useCallback(
    async (name: string, action: string, prompt?: string) => {
      try {
        const res = await tchelvisApi.controlWorkflow(name, action, prompt);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Workflow control failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleUpdateRole = useCallback(
    async (name: string, content: string) => {
      try {
        const res = await tchelvisApi.updateRole(name, content);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Update role failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const handleUpdateGateTemplate = useCallback(
    async (name: string, patch: Partial<GateTemplateDef>) => {
      try {
        const res = await tchelvisApi.updateGateTemplate(name, patch);
        applyWorkspaceState(res.state);
        showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Update gate failed', true);
      }
    },
    [applyWorkspaceState, showToast],
  );

  const selectedTicketId = selectedBoard?.kind === 'ticket' ? selectedBoard.id : null;

  const handleAssistantSend = useCallback(
    async (prompt: string) => {
      try {
        const res = await tchelvisApi.assistantChat(prompt, selectedTicketId);
        applyWorkspaceState(res.state);
        if (res.message) showToast(res.message);
      } catch (err) {
        showToast(err instanceof Error ? err.message : 'Assistant request failed', true);
      }
    },
    [selectedTicketId, applyWorkspaceState, showToast],
  );

  const handleAssistantApply = useCallback(async () => {
    try {
      const res = await tchelvisApi.assistantApply();
      applyWorkspaceState(res.state);
      showToast(res.message);
    } catch (err) {
      showToast(err instanceof Error ? err.message : 'Apply failed', true);
    }
  }, [applyWorkspaceState, showToast]);

  const handleAssistantDiscard = useCallback(async () => {
    try {
      const res = await tchelvisApi.assistantDiscard();
      applyWorkspaceState(res.state);
      showToast(res.message);
    } catch (err) {
      showToast(err instanceof Error ? err.message : 'Discard failed', true);
    }
  }, [applyWorkspaceState, showToast]);

  const handleAssistantClear = useCallback(async () => {
    try {
      const res = await tchelvisApi.assistantClear();
      applyWorkspaceState(res.state);
      showToast(res.message);
    } catch (err) {
      showToast(err instanceof Error ? err.message : 'Clear failed', true);
    }
  }, [applyWorkspaceState, showToast]);

  const handleAskSummarize = useCallback(
    (ticketId: string) => {
      setSection('assistant');
      void handleAssistantSend(`Summarize ticket ${ticketId}`);
    },
    [handleAssistantSend],
  );

  // Global keyboard shortcuts (Cmd/Ctrl+K + preserved single-key shortcuts)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setShowPalette((prev) => !prev);
        return;
      }

      const tag = (e.target as HTMLElement | null)?.tagName;
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;

      if (e.key === 'Escape') {
        if (showPalette) setShowPalette(false);
        else if (showKeys) setShowKeys(false);
        return;
      }

      if (showPalette || showKeys) return;

      if (e.key === '?') {
        e.preventDefault();
        setShowKeys(true);
        return;
      }
      if (e.key === 'T' || (e.key === 't' && !e.ctrlKey && !e.metaKey)) {
        e.preventDefault();
        toggleColorMode();
        return;
      }
      if (e.key === '1') {
        e.preventDefault();
        setSection('board');
        return;
      }
      if (e.key === '2') {
        e.preventDefault();
        setSection('workflows');
        return;
      }
      if (e.key === '3') {
        e.preventDefault();
        setSection('loops');
        return;
      }
      if (e.key === '4') {
        e.preventDefault();
        setSection('blocks');
        return;
      }
      if (e.key === '5') {
        e.preventDefault();
        setSection('assistant');
        return;
      }

      if (section === 'board') {
        if (e.key === 'n') {
          e.preventDefault();
          setBoardModalSignal({ type: 'new', seq: nextSeq() });
        } else if (e.key === 'r') {
          e.preventDefault();
          void handleSync();
        } else if (e.key === 's' && selectedTicketId) {
          e.preventDefault();
          setBoardModalSignal({ type: 'status', seq: nextSeq() });
        } else if (e.key === 'e' && selectedTicketId) {
          e.preventDefault();
          setBoardModalSignal({ type: 'edit', seq: nextSeq() });
        } else if (e.key === 'l' && selectedTicketId) {
          e.preventDefault();
          void handleLaunchTicketLoop(selectedTicketId);
        } else if (e.key === 'o') {
          e.preventDefault();
          setBoardModalSignal({ type: 'logs', seq: nextSeq() });
        } else if (e.key === 'a' && selectedTicketId) {
          e.preventDefault();
          handleAskSummarize(selectedTicketId);
        } else if (e.key === 'D' && selectedTicketId) {
          e.preventDefault();
          setBoardModalSignal({ type: 'delete', seq: nextSeq() });
        } else if (e.key === 'y') {
          e.preventDefault();
          setDoneCollapsed((v) => !v);
        }
      } else if (section === 'assistant') {
        if (e.key === 'i') {
          e.preventDefault();
          setAssistantSignal({ mode: 'focus', seq: nextSeq() });
        } else if (e.key === 'p') {
          e.preventDefault();
          setAssistantSignal({ mode: 'plan', seq: nextSeq() });
        } else if (e.key === 's' && selectedTicketId) {
          e.preventDefault();
          void handleAssistantSend(`Summarize ticket ${selectedTicketId}`);
        } else if (e.key === 'A' && state && state.pending_actions.length > 0) {
          e.preventDefault();
          void handleAssistantApply();
        } else if (e.key === 'D' && state && state.pending_actions.length > 0) {
          e.preventDefault();
          void handleAssistantDiscard();
        } else if (e.key === 'c') {
          e.preventDefault();
          void handleAssistantClear();
        }
      }
    };

    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [
    showPalette,
    showKeys,
    section,
    selectedTicketId,
    state,
    toggleColorMode,
    handleSync,
    handleLaunchTicketLoop,
    handleAskSummarize,
    handleAssistantSend,
    handleAssistantApply,
    handleAssistantDiscard,
    handleAssistantClear,
  ]);

  // Project ticket counts for sidebar
  const projectCounts = useMemo(() => {
    if (!state) return new Map<string, number>();
    const map = new Map<string, number>();
    for (const p of state.projects) {
      if (p.is_general) {
        const generalTickets = state.tickets.filter(
          (t) => t.repo_root === '' || t.feature === 'general',
        ).length;
        const looseRuns = state.loop_runs.filter((r) => !r.ticket_id).length;
        map.set(p.key, generalTickets + looseRuns);
      } else {
        const count = state.tickets.filter(
          (t) => t.repo_root === p.key && t.feature !== 'general',
        ).length;
        map.set(p.key, count);
      }
    }
    return map;
  }, [state]);

  if (!state) {
    return (
      <div className="flex h-screen w-screen flex-col items-center justify-center bg-[#F8F9FB] text-zinc-900 dark:bg-[#0B0E14] dark:text-zinc-100">
        {loadError ? (
          <div className="max-w-md rounded-xl border border-rose-500/30 bg-white p-6 text-center shadow-sm dark:bg-[#121620]">
            <AlertTriangle className="mx-auto mb-3 h-6 w-6 text-rose-500" />
            <div className="font-display text-sm font-semibold">
              Unable to connect to Tchelvis backend
            </div>
            <div className="mt-1.5 text-xs text-zinc-500 dark:text-zinc-400">{loadError}</div>
            <button
              type="button"
              onClick={() => void fetchState()}
              className="mt-4 cursor-pointer rounded-lg bg-blue-600 px-4 py-2 text-xs font-medium text-white hover:bg-blue-500"
            >
              Retry Connection
            </button>
          </div>
        ) : (
          <div className="flex items-center gap-2.5 text-sm text-zinc-500 dark:text-zinc-400">
            <Loader2 className="h-4 w-4 animate-spin text-blue-500" />
            <span>Loading Tchelvis workspace...</span>
          </div>
        )}
      </div>
    );
  }

  const activeProject =
    state.projects.find((p) => p.key === activeProjectKey) || state.projects[0];

  const navItems: Array<{
    id: NavSection;
    label: string;
    icon: React.ReactNode;
    badge?: number;
    badgeTone?: 'blue' | 'amber';
  }> = [
    {
      id: 'board',
      label: 'Board & Runs',
      icon: <LayoutList className="h-4 w-4" />,
      badge: runningLoopCount > 0 ? runningLoopCount : undefined,
      badgeTone: 'blue',
    },
    {
      id: 'workflows',
      label: 'Workflows',
      icon: <Workflow className="h-4 w-4" />,
      badge: runningWorkflowCount > 0 ? runningWorkflowCount : undefined,
      badgeTone: 'blue',
    },
    {
      id: 'loops',
      label: 'Loops',
      icon: <Repeat className="h-4 w-4" />,
    },
    {
      id: 'blocks',
      label: 'Blocks',
      icon: <Blocks className="h-4 w-4" />,
    },
    {
      id: 'assistant',
      label: 'Assistant',
      icon: <MessageSquare className="h-4 w-4" />,
      badge: state.pending_actions.length > 0 ? state.pending_actions.length : undefined,
      badgeTone: 'amber',
    },
  ];

  const handlePrimaryCta = () => {
    if (section === 'board') {
      setBoardModalSignal({ type: 'new', seq: nextSeq() });
    } else if (section === 'workflows') {
      setWfNewSignal({ kind: 'workflow', seq: nextSeq() });
    } else if (section === 'loops') {
      setWfNewSignal({ kind: 'loop', seq: nextSeq() });
    }
  };

  const primaryCtaLabel =
    section === 'board'
      ? 'New Ticket'
      : section === 'workflows'
        ? 'New Workflow'
        : section === 'loops'
          ? 'New Loop'
          : null;

  const sidebarContent = (
    <div className="flex h-full flex-col bg-white dark:bg-[#0F131C]">
      {/* Brand */}
      <div className="flex h-14 shrink-0 items-center justify-between border-b border-zinc-200 px-4 dark:border-zinc-800/80">
        <div className="flex min-w-0 items-center gap-2.5">
          <div className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg bg-blue-600 font-display text-xs font-bold text-white">
            T
          </div>
          <div className="min-w-0">
            <div className="truncate font-display text-sm font-semibold tracking-tight text-zinc-900 dark:text-zinc-100">
              Tchelvis
            </div>
            <div className="flex items-center gap-1 truncate font-mono text-[11px] text-zinc-400 dark:text-zinc-500">
              <GitBranch className="h-2.5 w-2.5 shrink-0" />
              <span className="truncate">{state.git_branch}</span>
            </div>
          </div>
        </div>
        <button
          type="button"
          onClick={() => setMobileNavOpen(false)}
          className="cursor-pointer rounded-md p-1 text-zinc-400 hover:bg-zinc-100 dark:hover:bg-zinc-800 lg:hidden"
        >
          <X className="h-4 w-4" />
        </button>
      </div>

      {/* Navigation + Projects */}
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-4">
        {/* Projects */}
        <div className="mb-5">
          <div className="mb-1.5 px-2 text-[11px] font-semibold uppercase tracking-wider text-zinc-400 dark:text-zinc-500">
            Projects
          </div>
          <div className="space-y-0.5">
            {state.projects.map((p) => {
              const active = p.key === activeProject?.key;
              const count = projectCounts.get(p.key) ?? 0;
              return (
                <button
                  key={p.key}
                  type="button"
                  onClick={() => {
                    setActiveProjectKey(p.key);
                    setSection('board');
                    setMobileNavOpen(false);
                  }}
                  className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-sm transition-colors ${
                    active && section === 'board'
                      ? 'bg-zinc-100 font-medium text-zinc-900 dark:bg-white/[0.07] dark:text-zinc-100'
                      : 'text-zinc-600 hover:bg-zinc-100/80 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.04] dark:hover:text-zinc-200'
                  }`}
                >
                  <div className="flex min-w-0 items-center gap-2">
                    {p.is_general ? (
                      <Inbox className="h-4 w-4 shrink-0 opacity-75" />
                    ) : (
                      <FolderGit2 className="h-4 w-4 shrink-0 opacity-75" />
                    )}
                    <span className="truncate">{p.label}</span>
                  </div>
                  <span className="shrink-0 font-mono text-xs text-zinc-400 tabular-nums dark:text-zinc-500">
                    {count}
                  </span>
                </button>
              );
            })}
          </div>
        </div>

        {/* Workspace Sections */}
        <div>
          <div className="mb-1.5 px-2 text-[11px] font-semibold uppercase tracking-wider text-zinc-400 dark:text-zinc-500">
            Workspace
          </div>
          <nav className="space-y-0.5">
            {navItems.map((item) => {
              const active = section === item.id;
              return (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => {
                    setSection(item.id);
                    setMobileNavOpen(false);
                  }}
                  className={`flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-2 text-left text-sm transition-colors ${
                    active
                      ? 'bg-blue-600/10 font-medium text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                      : 'text-zinc-600 hover:bg-zinc-100/80 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.04] dark:hover:text-zinc-200'
                  }`}
                >
                  <div className="flex min-w-0 items-center gap-2.5">
                    <span className="shrink-0 opacity-85">{item.icon}</span>
                    <span className="truncate">{item.label}</span>
                  </div>
                  {item.badge !== undefined && (
                    <span
                      className={`shrink-0 font-mono text-xs font-semibold tabular-nums ${
                        item.badgeTone === 'amber'
                          ? 'text-amber-600 dark:text-amber-400'
                          : 'text-blue-600 dark:text-blue-400'
                      }`}
                    >
                      {item.badge}
                    </span>
                  )}
                </button>
              );
            })}
          </nav>
        </div>
      </div>

      {/* Footer Utilities */}
      <div className="shrink-0 border-t border-zinc-200 p-3 dark:border-zinc-800/80">
        <div className="flex items-center justify-between gap-1">
          <button
            type="button"
            onClick={toggleColorMode}
            className="inline-flex flex-1 cursor-pointer items-center justify-center gap-2 whitespace-nowrap rounded-lg px-2.5 py-1.5 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-100 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.05] dark:hover:text-zinc-200"
            title="Toggle Light/Dark theme (T)"
          >
            {colorMode === 'dark' ? (
              <>
                <Sun className="h-3.5 w-3.5" />
                <span>Light</span>
              </>
            ) : (
              <>
                <Moon className="h-3.5 w-3.5" />
                <span>Dark</span>
              </>
            )}
          </button>
          <button
            type="button"
            onClick={() => setShowKeys(true)}
            className="inline-flex flex-1 cursor-pointer items-center justify-center gap-2 whitespace-nowrap rounded-lg px-2.5 py-1.5 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-100 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.05] dark:hover:text-zinc-200"
            title="Keyboard shortcuts (?)"
          >
            <Keyboard className="h-3.5 w-3.5" />
            <span>Shortcuts</span>
          </button>
        </div>
      </div>
    </div>
  );

  return (
    <div className="flex h-screen w-screen overflow-hidden bg-[#F8F9FB] text-zinc-900 dark:bg-[#0B0E14] dark:text-zinc-100">
      {/* Desktop Sidebar */}
      <aside className="hidden w-[248px] shrink-0 border-r border-zinc-200 dark:border-zinc-800/80 lg:block">
        {sidebarContent}
      </aside>

      {/* Mobile Drawer Sidebar */}
      {mobileNavOpen && (
        <div
          className="fixed inset-0 z-40 flex bg-black/50 backdrop-blur-[1px] lg:hidden"
          onClick={() => setMobileNavOpen(false)}
        >
          <div
            className="w-[260px] max-w-[82vw] border-r border-zinc-200 shadow-2xl dark:border-zinc-800"
            onClick={(e) => e.stopPropagation()}
          >
            {sidebarContent}
          </div>
        </div>
      )}

      {/* Main Column */}
      <div className="flex min-w-0 flex-1 flex-col">
        {/* Single-Row Top Header */}
        <header className="flex h-14 shrink-0 items-center justify-between gap-3 border-b border-zinc-200 bg-white/80 px-4 backdrop-blur-sm dark:border-zinc-800/80 dark:bg-[#0F131C]/80 sm:px-5">
          {/* Left Breadcrumb */}
          <div className="flex min-w-0 items-center gap-2">
            <button
              type="button"
              onClick={() => setMobileNavOpen(true)}
              className="cursor-pointer rounded-lg p-1.5 text-zinc-500 hover:bg-zinc-100 dark:text-zinc-400 dark:hover:bg-zinc-800 lg:hidden"
              aria-label="Open navigation"
            >
              <Menu className="h-4 w-4" />
            </button>

            <div className="flex min-w-0 items-center gap-1.5 text-sm">
              <span className="hidden truncate text-zinc-500 dark:text-zinc-400 sm:inline">
                {activeProject?.label || state.repo_name}
              </span>
              <ChevronRight className="hidden h-3.5 w-3.5 shrink-0 text-zinc-400 sm:inline" />
              <h1 className="truncate font-display font-semibold tracking-tight text-zinc-900 dark:text-zinc-100">
                {sectionTitle(section)}
              </h1>
            </div>
          </div>

          {/* Right Controls: Command Palette + Single Primary CTA */}
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={() => setShowPalette(true)}
              className="inline-flex cursor-pointer items-center gap-2 whitespace-nowrap rounded-lg border border-zinc-200 bg-zinc-50 px-2.5 py-1.5 text-xs text-zinc-500 transition-colors hover:border-zinc-300 hover:text-zinc-800 dark:border-zinc-800 dark:bg-[#121620] dark:text-zinc-400 dark:hover:border-zinc-700 dark:hover:text-zinc-200"
            >
              <Search className="h-3.5 w-3.5" />
              <span className="hidden sm:inline">Search or jump...</span>
              <kbd className="rounded border border-zinc-200 bg-white px-1.5 py-0.5 font-mono text-[10px] text-zinc-500 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-400">
                ⌘K
              </kbd>
            </button>

            {primaryCtaLabel && (
              <button
                type="button"
                onClick={handlePrimaryCta}
                className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-blue-500"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>{primaryCtaLabel}</span>
              </button>
            )}
          </div>
        </header>

        {/* Persistent Pending Assistant Actions Notice when outside Assistant */}
        {section !== 'assistant' && state.pending_actions.length > 0 && (
          <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-amber-500/25 bg-amber-500/[0.08] px-5 py-2 text-xs">
            <div className="flex items-center gap-2 font-medium text-amber-800 dark:text-amber-300">
              <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
              <span>
                {state.pending_actions.length} proposed assistant action(s) waiting for review
              </span>
            </div>
            <button
              type="button"
              onClick={() => setSection('assistant')}
              className="cursor-pointer font-semibold text-amber-800 underline underline-offset-2 hover:text-amber-900 dark:text-amber-300 dark:hover:text-amber-200"
            >
              Review in Assistant
            </button>
          </div>
        )}

        {/* Active View Canvas */}
        <main className="min-h-0 flex-1 overflow-hidden p-4 sm:p-5">
          {section === 'board' && (
            <BoardTab
              projects={state.projects}
              activeProjectKey={activeProjectKey}
              tickets={state.tickets}
              loopRuns={state.loop_runs}
              loops={state.loops}
              viewMode={boardView}
              onChangeViewMode={setBoardView}
              selected={selectedBoard}
              onSelect={setSelectedBoard}
              doneCollapsed={doneCollapsed}
              onToggleDone={() => setDoneCollapsed((v) => !v)}
              onSync={handleSync}
              onCreateTicket={handleCreateTicket}
              onUpdateTicket={handleUpdateTicket}
              onDeleteTicket={handleDeleteTicket}
              onLaunchLoop={handleLaunchTicketLoop}
              onStopRun={handleStopRun}
              onAskSummarize={handleAskSummarize}
              openModalSignal={boardModalSignal}
            />
          )}

          {(section === 'workflows' || section === 'loops' || section === 'blocks') && (
            <WorkflowsTab
              mode={section}
              workflows={state.workflows}
              loops={state.loops}
              roles={state.roles}
              gateTemplates={state.gate_templates}
              selectedWorkflowName={selectedWorkflowName}
              onSelectWorkflowName={setSelectedWorkflowName}
              selectedLoopName={selectedLoopName}
              onSelectLoopName={setSelectedLoopName}
              openNewSignal={wfNewSignal}
              onCreateLoop={handleCreateLoop}
              onUpdateLoop={handleUpdateLoop}
              onRunLoop={handleRunAdHocLoop}
              onCreateWorkflow={handleCreateWorkflow}
              onUpdateWorkflow={handleUpdateWorkflow}
              onRunWorkflow={handleRunWorkflow}
              onControlWorkflow={handleControlWorkflow}
              onUpdateRole={handleUpdateRole}
              onUpdateGateTemplate={handleUpdateGateTemplate}
            />
          )}

          {section === 'assistant' && (
            <AssistantTab
              messages={state.assistant_messages}
              pendingActions={state.pending_actions}
              provider={state.assistant_provider}
              selectedTicketId={selectedTicketId}
              onSend={handleAssistantSend}
              onApply={handleAssistantApply}
              onDiscard={handleAssistantDiscard}
              onClear={handleAssistantClear}
              inputSignal={assistantSignal}
            />
          )}
        </main>
      </div>

      {/* Command Palette (Cmd+K / Ctrl+K) */}
      <CommandPalette
        open={showPalette}
        onClose={() => setShowPalette(false)}
        colorMode={colorMode}
        tickets={state.tickets}
        loops={state.loops}
        workflows={state.workflows}
        onNavigate={setSection}
        onSetBoardView={setBoardView}
        onSelectTicket={(id) => {
          const ticket = state.tickets.find((t) => t.id === id);
          if (ticket) {
            setActiveProjectKey(
              ticket.repo_root === '' || ticket.feature === 'general'
                ? '__general__'
                : ticket.repo_root,
            );
          }
          setSelectedBoard({ kind: 'ticket', id });
        }}
        onSelectLoop={(name) => setSelectedLoopName(name)}
        onSelectWorkflow={(name) => setSelectedWorkflowName(name)}
        onNewTicket={() => setBoardModalSignal({ type: 'new', seq: nextSeq() })}
        onSyncTickets={() => void handleSync()}
        onToggleTheme={toggleColorMode}
        onOpenShortcuts={() => setShowKeys(true)}
      />

      {/* Keyboard Shortcuts Modal */}
      {showKeys && <KeysModal section={section} onClose={() => setShowKeys(false)} />}

      {/* Floating Toast (bottom-right, 5s TTL) */}
      {toast && (
        <div
          key={toast.seq}
          className={`fixed right-5 bottom-5 z-50 flex max-w-md items-center gap-3 rounded-xl border px-4 py-2.5 text-xs font-medium shadow-xl ${
            toast.isError
              ? 'border-rose-500/40 bg-white text-rose-600 dark:bg-[#121620] dark:text-rose-400'
              : 'border-zinc-200 bg-white text-zinc-800 dark:border-zinc-700 dark:bg-[#121620] dark:text-zinc-100'
          }`}
        >
          <span>{toast.text}</span>
          <button
            type="button"
            onClick={() => setToast(null)}
            className="cursor-pointer rounded p-0.5 text-zinc-400 hover:text-zinc-700 dark:hover:text-zinc-200"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}
    </div>
  );
}

export default App;
