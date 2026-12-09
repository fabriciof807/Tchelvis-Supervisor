import React, { useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowUp,
  Bot,
  Check,
  Eraser,
  FileText,
  GitBranch,
  Loader2,
  Sparkles,
  User,
  X,
} from 'lucide-react';
import type { AssistantAction, AssistantMessage } from '../types';
import { MarkdownView } from './MarkdownView';

interface AssistantTabProps {
  messages: AssistantMessage[];
  pendingActions: AssistantAction[];
  provider: string;
  selectedTicketId: string | null;
  onSend: (prompt: string) => Promise<void>;
  onApply: () => Promise<void>;
  onDiscard: () => Promise<void>;
  onClear: () => Promise<void>;
  inputSignal: { mode: 'focus' | 'plan'; seq: number } | null;
}

export const AssistantTab: React.FC<AssistantTabProps> = ({
  messages,
  pendingActions,
  provider,
  selectedTicketId,
  onSend,
  onApply,
  onDiscard,
  onClear,
  inputSignal,
}) => {
  const [input, setInput] = useState('');
  const [sending, setSending] = useState(false);
  const inputRef = useRef<HTMLTextAreaElement | null>(null);
  const scrollRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, [messages.length, sending]);

  const lastSeq = useRef(-1);
  useEffect(() => {
    if (!inputSignal || inputSignal.seq === lastSeq.current) return;
    lastSeq.current = inputSignal.seq;
    if (inputSignal.mode === 'plan') {
      setInput((prev) => (prev.trim() ? prev : '/plan '));
    }
    inputRef.current?.focus();
  }, [inputSignal]);

  const submit = async (text?: string) => {
    const prompt = (text ?? input).trim();
    if (!prompt || sending) return;
    if (text === undefined) setInput('');
    setSending(true);
    try {
      await onSend(prompt);
    } finally {
      setSending(false);
    }
  };

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden rounded-xl border border-zinc-200 bg-white dark:border-zinc-800 dark:bg-[#121620]">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200 px-5 py-3 dark:border-zinc-800">
        <div className="flex items-center gap-2.5">
          <Sparkles className="h-4 w-4 text-blue-500" />
          <span className="font-display text-sm font-semibold text-zinc-900 dark:text-zinc-100">
            Board Assistant
          </span>
          <span className="text-xs text-zinc-400">·</span>
          <span className="font-mono text-xs text-zinc-500 dark:text-zinc-400">
            {provider} · board-aware
          </span>
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() => {
              setInput((prev) => (prev.trim() ? prev : '/plan '));
              inputRef.current?.focus();
            }}
            className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
          >
            <GitBranch className="h-3.5 w-3.5 text-blue-500" />
            <span>/plan</span>
          </button>
          <button
            type="button"
            onClick={() =>
              selectedTicketId && void submit(`Summarize ticket ${selectedTicketId}`)
            }
            disabled={!selectedTicketId || sending}
            className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 disabled:cursor-not-allowed disabled:opacity-40 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200 dark:hover:bg-zinc-800"
          >
            <FileText className="h-3.5 w-3.5 text-zinc-500" />
            <span>Summarize ticket</span>
          </button>
          <button
            type="button"
            onClick={() => void onClear()}
            disabled={messages.length === 0 && pendingActions.length === 0}
            className="inline-flex cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-lg border border-zinc-200 bg-white px-2.5 py-1.5 text-xs font-medium text-zinc-600 transition-colors hover:bg-zinc-50 disabled:cursor-not-allowed disabled:opacity-40 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-400 dark:hover:bg-zinc-800"
          >
            <Eraser className="h-3.5 w-3.5" />
            <span>Clear</span>
          </button>
        </div>
      </div>

      {/* Messages / Empty State */}
      <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto px-5 py-6">
        {messages.length === 0 ? (
          <div className="mx-auto max-w-2xl py-8">
            <h2 className="font-display text-lg font-semibold tracking-tight text-zinc-900 dark:text-zinc-100">
              Ask about your board, plan work, or summarize tickets
            </h2>
            <p className="mt-1.5 text-sm text-zinc-500 dark:text-zinc-400">
              All proposed ticket mutations wait for explicit confirmation before touching{' '}
              <span className="font-mono text-xs">orch.db</span>.
            </p>

            <div className="mt-6 grid grid-cols-1 gap-3 sm:grid-cols-2">
              <button
                type="button"
                onClick={() => void submit('What is blocked right now?')}
                className="flex cursor-pointer flex-col items-start rounded-xl border border-zinc-200 bg-zinc-50/50 p-4 text-left transition-colors hover:border-blue-500/40 hover:bg-blue-600/[0.04] dark:border-zinc-800 dark:bg-[#0E121B] dark:hover:border-blue-500/40"
              >
                <span className="text-sm font-medium text-zinc-900 dark:text-zinc-100">
                  What is blocked right now?
                </span>
                <span className="mt-1 text-xs text-zinc-500 dark:text-zinc-400">
                  Inspect dependency bottlenecks and failing runs
                </span>
              </button>

              <button
                type="button"
                onClick={() => {
                  setInput('/plan ');
                  inputRef.current?.focus();
                }}
                className="flex cursor-pointer flex-col items-start rounded-xl border border-zinc-200 bg-zinc-50/50 p-4 text-left transition-colors hover:border-blue-500/40 hover:bg-blue-600/[0.04] dark:border-zinc-800 dark:bg-[#0E121B] dark:hover:border-blue-500/40"
              >
                <span className="font-mono text-sm font-medium text-blue-600 dark:text-blue-400">
                  /plan &lt;goal&gt;
                </span>
                <span className="mt-1 text-xs text-zinc-500 dark:text-zinc-400">
                  Draft tickets with dependencies for review before applying
                </span>
              </button>

              {selectedTicketId && (
                <button
                  type="button"
                  onClick={() => void submit(`Summarize ticket ${selectedTicketId}`)}
                  className="flex cursor-pointer flex-col items-start rounded-xl border border-zinc-200 bg-zinc-50/50 p-4 text-left transition-colors hover:border-blue-500/40 hover:bg-blue-600/[0.04] dark:border-zinc-800 dark:bg-[#0E121B] dark:hover:border-blue-500/40 sm:col-span-2"
                >
                  <span className="text-sm font-medium text-zinc-900 dark:text-zinc-100">
                    Summarize selected ticket
                  </span>
                  <span className="mt-1 font-mono text-xs text-zinc-500 dark:text-zinc-400">
                    {selectedTicketId}
                  </span>
                </button>
              )}
            </div>
          </div>
        ) : (
          <div className="mx-auto max-w-3xl space-y-4">
            {messages.map((msg) => {
              const isUser = msg.role === 'user';
              return (
                <div
                  key={msg.id}
                  className={`rounded-xl border px-4 py-3.5 ${
                    isUser
                      ? 'border-blue-500/25 bg-blue-600/[0.05] dark:border-blue-500/25 dark:bg-blue-500/[0.07]'
                      : 'border-zinc-200 bg-zinc-50/60 dark:border-zinc-800 dark:bg-[#0E121B]'
                  }`}
                >
                  <div className="mb-2 flex items-center gap-2 text-xs font-semibold">
                    {isUser ? (
                      <>
                        <User className="h-3.5 w-3.5 text-blue-600 dark:text-blue-400" />
                        <span className="text-blue-700 dark:text-blue-300">You</span>
                      </>
                    ) : (
                      <>
                        <Bot className="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
                        <span className="text-zinc-700 dark:text-zinc-200">Assistant</span>
                      </>
                    )}
                  </div>
                  <MarkdownView content={msg.content} />
                </div>
              );
            })}

            {sending && (
              <div className="flex items-center gap-2 px-1 text-xs text-zinc-500 dark:text-zinc-400">
                <Loader2 className="h-3.5 w-3.5 animate-spin text-blue-500" />
                <span>Analyzing board state...</span>
              </div>
            )}
          </div>
        )}
      </div>

      {/* Pending orch.db Actions Confirmation Banner */}
      {pendingActions.length > 0 && (
        <div className="mx-5 mb-3 rounded-xl border border-amber-500/35 bg-amber-500/[0.07] px-4 py-3">
          <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2 text-xs font-semibold text-amber-700 dark:text-amber-300">
              <AlertTriangle className="h-4 w-4 shrink-0" />
              <span>
                {pendingActions.length} proposed orch.db action(s) waiting for confirmation
              </span>
            </div>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => void onApply()}
                className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-lg bg-emerald-600 px-3 py-1 text-xs font-medium text-white transition-colors hover:bg-emerald-500"
              >
                <Check className="h-3.5 w-3.5" />
                <span>Apply</span>
              </button>
              <button
                type="button"
                onClick={() => void onDiscard()}
                className="inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-lg border border-zinc-300 bg-white px-3 py-1 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-300 dark:hover:bg-zinc-800"
              >
                <X className="h-3.5 w-3.5" />
                <span>Discard</span>
              </button>
            </div>
          </div>

          <div className="max-h-28 space-y-1 overflow-y-auto font-mono text-xs text-zinc-700 dark:text-zinc-300">
            {pendingActions.map((act, idx) =>
              act.action === 'create_ticket' ? (
                <div key={idx} className="truncate">
                  <span className="font-semibold text-emerald-600 dark:text-emerald-400">+ </span>
                  create {act.feature ? `${act.feature}/` : ''}
                  {act.id || 'auto'}: &quot;{act.title}&quot;
                </div>
              ) : (
                <div key={idx} className="truncate">
                  <span className="font-semibold text-amber-600 dark:text-amber-400">~ </span>
                  update {act.id}:{' '}
                  {[act.status ? `status→${act.status}` : '', act.summary_md ? 'summary' : '']
                    .filter(Boolean)
                    .join(', ')}
                </div>
              ),
            )}
          </div>
        </div>
      )}

      {/* Composer */}
      <div className="border-t border-zinc-200 px-5 py-3.5 dark:border-zinc-800">
        <div className="mx-auto max-w-3xl rounded-xl border border-zinc-200 bg-zinc-50/70 p-2.5 transition-colors focus-within:border-blue-500/60 dark:border-zinc-800 dark:bg-[#0B0E14]">
          <div className="flex items-end gap-2.5">
            <textarea
              ref={inputRef}
              rows={2}
              value={input}
              onChange={(e) => setInput(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey) {
                  e.preventDefault();
                  void submit();
                }
              }}
              placeholder="Ask about blocked tickets, type /plan <goal>, or press i to focus..."
              className="min-w-0 flex-1 resize-none bg-transparent px-1 py-0.5 text-sm text-zinc-900 placeholder:text-zinc-400 focus:outline-none dark:text-zinc-100 dark:placeholder:text-zinc-500"
            />
            <button
              type="button"
              onClick={() => void submit()}
              disabled={sending || !input.trim()}
              className="inline-flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-lg bg-blue-600 text-white transition-colors hover:bg-blue-500 disabled:cursor-not-allowed disabled:opacity-40"
              title="Send (Enter)"
            >
              <ArrowUp className="h-4 w-4" />
            </button>
          </div>
          <div className="mt-1.5 flex items-center justify-between px-1 text-[11px] text-zinc-400 dark:text-zinc-500">
            <span>Enter to send · Shift+Enter for newline</span>
            <span>Shortcuts: i focus · p /plan · s summarize</span>
          </div>
        </div>
      </div>
    </div>
  );
};
