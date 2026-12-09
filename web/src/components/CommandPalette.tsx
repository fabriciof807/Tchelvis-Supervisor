import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Blocks,
  GitBranch,
  Kanban,
  Keyboard,
  LayoutList,
  MessageSquare,
  Moon,
  Network,
  Plus,
  RefreshCw,
  Repeat,
  Search,
  Sun,
  Workflow,
} from 'lucide-react';
import type { ColorMode } from '../themes';
import type { LoopDef, TicketRecord, WorkflowDef } from '../types';

export type NavSection = 'board' | 'workflows' | 'loops' | 'blocks' | 'assistant';
export type BoardViewMode = 'list' | 'kanban' | 'dag';

interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  colorMode: ColorMode;
  tickets: TicketRecord[];
  loops: LoopDef[];
  workflows: WorkflowDef[];
  onNavigate: (section: NavSection) => void;
  onSetBoardView: (mode: BoardViewMode) => void;
  onSelectTicket: (id: string) => void;
  onSelectLoop: (name: string) => void;
  onSelectWorkflow: (name: string) => void;
  onNewTicket: () => void;
  onSyncTickets: () => void;
  onToggleTheme: () => void;
  onOpenShortcuts: () => void;
}

interface PaletteItem {
  id: string;
  group: 'Actions' | 'Navigation' | 'Tickets' | 'Loops & Workflows';
  label: string;
  sublabel?: string;
  shortcut?: string;
  icon: React.ReactNode;
  run: () => void;
}

export const CommandPalette: React.FC<CommandPaletteProps> = ({
  open,
  onClose,
  colorMode,
  tickets,
  loops,
  workflows,
  onNavigate,
  onSetBoardView,
  onSelectTicket,
  onSelectLoop,
  onSelectWorkflow,
  onNewTicket,
  onSyncTickets,
  onToggleTheme,
  onOpenShortcuts,
}) => {
  const [query, setQuery] = useState('');
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (open) {
      setQuery('');
      setActiveIndex(0);
      window.setTimeout(() => inputRef.current?.focus(), 10);
    }
  }, [open]);

  const items = useMemo<PaletteItem[]>(() => {
    const base: PaletteItem[] = [
      {
        id: 'act-new-ticket',
        group: 'Actions',
        label: 'New Ticket',
        sublabel: 'Create a ticket in the active project',
        shortcut: 'N',
        icon: <Plus className="h-4 w-4" />,
        run: () => {
          onNavigate('board');
          onNewTicket();
        },
      },
      {
        id: 'act-sync',
        group: 'Actions',
        label: 'Sync Tickets from Disk',
        sublabel: 'Reload .loops/tickets/ markdown files',
        shortcut: 'R',
        icon: <RefreshCw className="h-4 w-4" />,
        run: () => onSyncTickets(),
      },
      {
        id: 'act-view-list',
        group: 'Actions',
        label: 'Board View: Grouped List',
        sublabel: 'Master-detail grouped list',
        icon: <LayoutList className="h-4 w-4" />,
        run: () => {
          onNavigate('board');
          onSetBoardView('list');
        },
      },
      {
        id: 'act-view-kanban',
        group: 'Actions',
        label: 'Board View: Kanban Columns',
        sublabel: 'In Progress, Ready, Backlog, Done',
        icon: <Kanban className="h-4 w-4" />,
        run: () => {
          onNavigate('board');
          onSetBoardView('kanban');
        },
      },
      {
        id: 'act-view-dag',
        group: 'Actions',
        label: 'Board View: Dependency DAG',
        sublabel: 'Interactive topological ticket graph',
        icon: <Network className="h-4 w-4" />,
        run: () => {
          onNavigate('board');
          onSetBoardView('dag');
        },
      },
      {
        id: 'act-theme',
        group: 'Actions',
        label: colorMode === 'dark' ? 'Switch to Light Mode' : 'Switch to Dark Mode',
        shortcut: 'T',
        icon: colorMode === 'dark' ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />,
        run: () => onToggleTheme(),
      },
      {
        id: 'act-keys',
        group: 'Actions',
        label: 'Keyboard Shortcuts',
        shortcut: '?',
        icon: <Keyboard className="h-4 w-4" />,
        run: () => onOpenShortcuts(),
      },
      {
        id: 'nav-board',
        group: 'Navigation',
        label: 'Go to Board & Runs',
        shortcut: '1',
        icon: <LayoutList className="h-4 w-4" />,
        run: () => onNavigate('board'),
      },
      {
        id: 'nav-workflows',
        group: 'Navigation',
        label: 'Go to Workflows',
        shortcut: '2',
        icon: <Workflow className="h-4 w-4" />,
        run: () => onNavigate('workflows'),
      },
      {
        id: 'nav-loops',
        group: 'Navigation',
        label: 'Go to Loops',
        shortcut: '3',
        icon: <Repeat className="h-4 w-4" />,
        run: () => onNavigate('loops'),
      },
      {
        id: 'nav-blocks',
        group: 'Navigation',
        label: 'Go to Blocks (Roles & Gates)',
        shortcut: '4',
        icon: <Blocks className="h-4 w-4" />,
        run: () => onNavigate('blocks'),
      },
      {
        id: 'nav-assistant',
        group: 'Navigation',
        label: 'Go to Assistant',
        shortcut: '5',
        icon: <MessageSquare className="h-4 w-4" />,
        run: () => onNavigate('assistant'),
      },
    ];

    const loopItems: PaletteItem[] = loops.map((lp) => ({
      id: `lp-${lp.name}`,
      group: 'Loops & Workflows',
      label: lp.name,
      sublabel: `Loop · ${lp.stages.length} stages`,
      icon: <Repeat className="h-4 w-4" />,
      run: () => {
        onSelectLoop(lp.name);
        onNavigate('loops');
      },
    }));

    const wfItems: PaletteItem[] = workflows.map((wf) => ({
      id: `wf-${wf.name}`,
      group: 'Loops & Workflows',
      label: wf.name,
      sublabel: `Workflow · ${wf.steps.length} steps`,
      icon: <Workflow className="h-4 w-4" />,
      run: () => {
        onSelectWorkflow(wf.name);
        onNavigate('workflows');
      },
    }));

    const ticketItems: PaletteItem[] = tickets.map((t) => ({
      id: `tk-${t.id}`,
      group: 'Tickets',
      label: `${t.id} — ${t.title}`,
      sublabel: `${t.status} · ${t.feature}`,
      icon: <GitBranch className="h-4 w-4" />,
      run: () => {
        onSelectTicket(t.id);
        onNavigate('board');
      },
    }));

    return [...base, ...loopItems, ...wfItems, ...ticketItems];
  }, [
    colorMode,
    tickets,
    loops,
    workflows,
    onNavigate,
    onSetBoardView,
    onSelectTicket,
    onSelectLoop,
    onSelectWorkflow,
    onNewTicket,
    onSyncTickets,
    onToggleTheme,
    onOpenShortcuts,
  ]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) {
      return items.filter((i) => i.group !== 'Tickets').slice(0, 14);
    }
    return items
      .filter(
        (i) =>
          i.label.toLowerCase().includes(q) ||
          (i.sublabel && i.sublabel.toLowerCase().includes(q)),
      )
      .slice(0, 18);
  }, [items, query]);

  useEffect(() => {
    setActiveIndex(0);
  }, [query]);

  if (!open) return null;

  const groups: PaletteItem['group'][] = [
    'Actions',
    'Navigation',
    'Loops & Workflows',
    'Tickets',
  ];

  const executeItem = (item: PaletteItem) => {
    onClose();
    item.run();
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/50 px-4 pt-[12vh] backdrop-blur-[2px]"
      onClick={onClose}
    >
      <div
        className="w-full max-w-xl overflow-hidden rounded-xl border border-zinc-200 bg-white shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-3 border-b border-zinc-200 px-4 py-3 dark:border-zinc-800">
          <Search className="h-4 w-4 shrink-0 text-zinc-400" />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                onClose();
              } else if (e.key === 'ArrowDown') {
                e.preventDefault();
                setActiveIndex((i) => Math.min(filtered.length - 1, i + 1));
              } else if (e.key === 'ArrowUp') {
                e.preventDefault();
                setActiveIndex((i) => Math.max(0, i - 1));
              } else if (e.key === 'Enter' && filtered[activeIndex]) {
                e.preventDefault();
                executeItem(filtered[activeIndex]);
              }
            }}
            placeholder="Search tickets, loops, views, or actions..."
            className="w-full bg-transparent text-sm text-zinc-900 placeholder:text-zinc-400 focus:outline-none dark:text-zinc-100 dark:placeholder:text-zinc-500"
          />
          <kbd className="rounded border border-zinc-200 px-1.5 py-0.5 font-mono text-[11px] text-zinc-500 dark:border-zinc-700 dark:text-zinc-400">
            Esc
          </kbd>
        </div>

        <div className="max-h-[380px] overflow-y-auto p-2">
          {filtered.length === 0 ? (
            <div className="py-10 text-center text-sm text-zinc-500 dark:text-zinc-400">
              No matching commands or tickets.
            </div>
          ) : (
            groups.map((groupName) => {
              const groupItems = filtered.filter((x) => x.group === groupName);
              if (groupItems.length === 0) return null;
              return (
                <div key={groupName} className="mb-2 last:mb-0">
                  <div className="px-2.5 py-1 text-[11px] font-medium text-zinc-400 dark:text-zinc-500">
                    {groupName}
                  </div>
                  {groupItems.map((item) => {
                    const globalIdx = filtered.indexOf(item);
                    const active = globalIdx === activeIndex;
                    return (
                      <button
                        key={item.id}
                        type="button"
                        onMouseEnter={() => setActiveIndex(globalIdx)}
                        onClick={() => executeItem(item)}
                        className={`flex w-full cursor-pointer items-center justify-between gap-3 rounded-lg px-2.5 py-2 text-left text-sm transition-colors ${
                          active
                            ? 'bg-blue-600/10 text-blue-700 dark:bg-blue-500/15 dark:text-blue-300'
                            : 'text-zinc-700 hover:bg-zinc-100 dark:text-zinc-300 dark:hover:bg-white/[0.04]'
                        }`}
                      >
                        <div className="flex min-w-0 items-center gap-2.5">
                          <span className="shrink-0 opacity-75">{item.icon}</span>
                          <div className="min-w-0">
                            <div className="truncate font-medium">{item.label}</div>
                            {item.sublabel && (
                              <div className="truncate text-xs text-zinc-500 dark:text-zinc-400">
                                {item.sublabel}
                              </div>
                            )}
                          </div>
                        </div>
                        {item.shortcut && (
                          <kbd className="shrink-0 rounded border border-zinc-200 px-1.5 py-0.5 font-mono text-[11px] text-zinc-500 dark:border-zinc-700 dark:text-zinc-400">
                            {item.shortcut}
                          </kbd>
                        )}
                      </button>
                    );
                  })}
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
};
