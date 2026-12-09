import React from 'react';
import { X } from 'lucide-react';
import type { NavSection } from './CommandPalette';

interface KeysModalProps {
  section: NavSection;
  onClose: () => void;
}

interface KeyRow {
  keys: string[];
  desc: string;
}

export const KeysModal: React.FC<KeysModalProps> = ({ section, onClose }) => {
  const globalKeys: KeyRow[] = [
    { keys: ['⌘/Ctrl', 'K'], desc: 'Open Command Palette' },
    { keys: ['1', '–', '5'], desc: 'Switch workspace section' },
    { keys: ['T'], desc: 'Toggle Dark / Light mode' },
    { keys: ['Y'], desc: 'Copy selected ticket summary' },
    { keys: ['?'], desc: 'Show or close shortcuts' },
  ];

  let sectionTitle = 'Board & Runs';
  let sectionKeys: KeyRow[] = [];

  if (section === 'board') {
    sectionTitle = 'Board & Runs';
    sectionKeys = [
      { keys: ['N'], desc: 'Create new ticket' },
      { keys: ['R'], desc: 'Sync tickets from disk' },
      { keys: ['S'], desc: 'Change ticket status' },
      { keys: ['E'], desc: 'Edit selected ticket' },
      { keys: ['L'], desc: 'Launch loop for ticket' },
      { keys: ['O'], desc: 'Open raw run logs' },
      { keys: ['A'], desc: 'Ask Assistant to summarize ticket' },
      { keys: ['Shift', 'D'], desc: 'Delete selected ticket' },
    ];
  } else if (section === 'workflows') {
    sectionTitle = 'Workflows';
    sectionKeys = [
      { keys: ['N'], desc: 'Create new workflow' },
      { keys: ['V'], desc: 'View workflow TOML' },
    ];
  } else if (section === 'loops') {
    sectionTitle = 'Loops';
    sectionKeys = [
      { keys: ['N'], desc: 'Create new loop' },
      { keys: ['V'], desc: 'View loop TOML' },
      { keys: ['-', '+'], desc: 'Adjust max cycles' },
    ];
  } else if (section === 'blocks') {
    sectionTitle = 'Blocks';
    sectionKeys = [{ keys: ['E'], desc: 'Edit selected role or gate template' }];
  } else {
    sectionTitle = 'Assistant';
    sectionKeys = [
      { keys: ['I'], desc: 'Focus message composer' },
      { keys: ['P'], desc: 'Prefill /plan prompt' },
      { keys: ['B'], desc: 'Ask what is blocked right now' },
      { keys: ['Shift', 'A'], desc: 'Apply proposed orch.db actions' },
      { keys: ['Shift', 'D'], desc: 'Discard proposed actions' },
      { keys: ['C'], desc: 'Clear conversation' },
    ];
  }

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4 backdrop-blur-[2px]"
      onClick={onClose}
    >
      <div
        className="w-full max-w-2xl rounded-xl border border-zinc-200 bg-white p-6 shadow-2xl dark:border-zinc-800 dark:bg-[#121620]"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="mb-5 flex items-center justify-between border-b border-zinc-200 pb-3 dark:border-zinc-800">
          <div>
            <h2 className="font-display text-base font-semibold text-zinc-950 dark:text-zinc-50">
              Keyboard Shortcuts
            </h2>
            <p className="text-xs text-zinc-500 dark:text-zinc-400">
              Fast keyboard navigation preserved alongside mouse controls
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="cursor-pointer rounded-lg p-1.5 text-zinc-400 hover:bg-zinc-100 hover:text-zinc-700 dark:hover:bg-white/[0.06] dark:hover:text-zinc-200"
            aria-label="Close keyboard shortcuts"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="grid gap-6 md:grid-cols-2">
          <div>
            <div className="mb-2.5 text-xs font-medium text-zinc-400 dark:text-zinc-500">
              Global
            </div>
            <div className="space-y-2.5">
              {globalKeys.map((row) => (
                <div
                  key={row.desc}
                  className="flex items-center justify-between gap-3 text-sm"
                >
                  <span className="text-zinc-700 dark:text-zinc-300">{row.desc}</span>
                  <div className="flex shrink-0 items-center gap-1">
                    {row.keys.map((k, idx) => (
                      <kbd
                        key={idx}
                        className="rounded border border-zinc-200 bg-zinc-50 px-1.5 py-0.5 font-mono text-[11px] text-zinc-600 dark:border-zinc-700 dark:bg-white/[0.04] dark:text-zinc-300"
                      >
                        {k}
                      </kbd>
                    ))}
                  </div>
                </div>
              ))}
            </div>
          </div>

          <div>
            <div className="mb-2.5 text-xs font-medium text-zinc-400 dark:text-zinc-500">
              {sectionTitle}
            </div>
            <div className="space-y-2.5">
              {sectionKeys.map((row) => (
                <div
                  key={row.desc}
                  className="flex items-center justify-between gap-3 text-sm"
                >
                  <span className="text-zinc-700 dark:text-zinc-300">{row.desc}</span>
                  <div className="flex shrink-0 items-center gap-1">
                    {row.keys.map((k, idx) => (
                      <kbd
                        key={idx}
                        className="rounded border border-zinc-200 bg-zinc-50 px-1.5 py-0.5 font-mono text-[11px] text-zinc-600 dark:border-zinc-700 dark:bg-white/[0.04] dark:text-zinc-300"
                      >
                        {k}
                      </kbd>
                    ))}
                  </div>
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
