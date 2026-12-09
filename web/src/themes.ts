import type { TicketStatus } from './types';

export type ColorMode = 'dark' | 'light';

export function isCompleteStatus(status: TicketStatus): boolean {
  return status === 'done' || status === 'merged' || status === 'cancelled';
}

export function ticketBoardColumn(
  status: TicketStatus,
): 'in_progress' | 'ready_blocked' | 'backlog' | 'done' {
  switch (status) {
    case 'running':
      return 'in_progress';
    case 'ready':
    case 'needs_decision':
    case 'failed':
      return 'ready_blocked';
    case 'backlog':
      return 'backlog';
    case 'done':
    case 'merged':
    case 'cancelled':
      return 'done';
  }
}

export interface StatusMeta {
  label: string;
  textClass: string;
  strokeColor: string;
}

export function getTicketStatusMeta(status: TicketStatus): StatusMeta {
  switch (status) {
    case 'running':
      return {
        label: 'Running',
        textClass: 'text-blue-600 dark:text-blue-400',
        strokeColor: '#3B82F6',
      };
    case 'ready':
      return {
        label: 'Ready',
        textClass: 'text-sky-600 dark:text-sky-400',
        strokeColor: '#0EA5E9',
      };
    case 'needs_decision':
      return {
        label: 'Needs Decision',
        textClass: 'text-amber-600 dark:text-amber-400',
        strokeColor: '#D97706',
      };
    case 'failed':
      return {
        label: 'Failed',
        textClass: 'text-red-600 dark:text-red-400',
        strokeColor: '#DC2626',
      };
    case 'backlog':
      return {
        label: 'Backlog',
        textClass: 'text-zinc-500 dark:text-zinc-400',
        strokeColor: '#71717A',
      };
    case 'done':
      return {
        label: 'Done',
        textClass: 'text-emerald-600 dark:text-emerald-400',
        strokeColor: '#16A34A',
      };
    case 'merged':
      return {
        label: 'Merged',
        textClass: 'text-emerald-600 dark:text-emerald-400',
        strokeColor: '#16A34A',
      };
    case 'cancelled':
      return {
        label: 'Cancelled',
        textClass: 'text-zinc-400 dark:text-zinc-500',
        strokeColor: '#71717A',
      };
  }
}

export function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${ms}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

export function formatRelativeTime(tsMs: number): string {
  const diff = Math.max(0, Date.now() - tsMs);
  const mins = Math.floor(diff / 60000);
  if (mins < 1) return 'just now';
  if (mins < 60) return `${mins}m ago`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h ago`;
  const days = Math.floor(hrs / 24);
  return `${days}d ago`;
}
