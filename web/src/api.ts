import type {
  GateTemplateDef,
  LoopDef,
  TicketRecord,
  WorkflowDef,
  WorkspaceState,
} from './types';

/**
 * Typed HTTP client for the Tchelvis backend API (/api/*).
 * Designed to work identically against the local Express dev bridge
 * or a future Rust `tchelvis web` HTTP server exposing the same JSON contract.
 */
async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    headers: { 'Content-Type': 'application/json' },
    ...init,
  });
  const data = (await res.json()) as T & { error?: string };
  if (!res.ok) {
    throw new Error(data.error || `Request failed (${res.status})`);
  }
  return data;
}

function encodeTicketPath(id: string): string {
  return encodeURIComponent(id).replace(/%2F/g, '/');
}

export const tchelvisApi = {
  getState: () => requestJson<WorkspaceState>('/api/state'),

  syncTickets: () =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/tickets/sync', {
      method: 'POST',
    }),

  createTicket: (payload: {
    title: string;
    feature: string;
    workflow: string;
    blocked_by: string[];
    briefing_md: string;
    is_general: boolean;
  }) =>
    requestJson<{ ticket: TicketRecord; message: string; state: WorkspaceState }>(
      '/api/tickets',
      {
        method: 'POST',
        body: JSON.stringify(payload),
      },
    ),

  updateTicket: (id: string, patch: Partial<TicketRecord>) =>
    requestJson<{ ticket: TicketRecord; message: string; state: WorkspaceState }>(
      `/api/tickets/${encodeTicketPath(id)}`,
      {
        method: 'PATCH',
        body: JSON.stringify(patch),
      },
    ),

  deleteTicket: (id: string) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/tickets/${encodeTicketPath(id)}`,
      { method: 'DELETE' },
    ),

  launchLoop: (payload: {
    loop_name?: string;
    ticket_id?: string | null;
    prompt?: string;
  }) =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/loops/run', {
      method: 'POST',
      body: JSON.stringify(payload),
    }),

  stopRun: (runId: string) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/runs/${encodeURIComponent(runId)}/stop`,
      { method: 'POST' },
    ),

  createLoop: (name: string, description: string) =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/loops', {
      method: 'POST',
      body: JSON.stringify({ name, description }),
    }),

  updateLoop: (name: string, patch: Partial<LoopDef>) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/loops/${encodeURIComponent(name)}`,
      {
        method: 'PUT',
        body: JSON.stringify(patch),
      },
    ),

  createWorkflow: (name: string, description: string) =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/workflows', {
      method: 'POST',
      body: JSON.stringify({ name, description }),
    }),

  updateWorkflow: (name: string, patch: Partial<WorkflowDef>) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/workflows/${encodeURIComponent(name)}`,
      {
        method: 'PUT',
        body: JSON.stringify(patch),
      },
    ),

  runWorkflow: (name: string) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/workflows/${encodeURIComponent(name)}/run`,
      { method: 'POST' },
    ),

  controlWorkflow: (name: string, action: string, prompt?: string) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/workflows/${encodeURIComponent(name)}/control`,
      {
        method: 'POST',
        body: JSON.stringify({ action, prompt }),
      },
    ),

  updateRole: (name: string, content: string) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/blocks/roles/${encodeURIComponent(name)}`,
      {
        method: 'PUT',
        body: JSON.stringify({ content }),
      },
    ),

  updateGateTemplate: (name: string, patch: Partial<GateTemplateDef>) =>
    requestJson<{ message: string; state: WorkspaceState }>(
      `/api/blocks/gates/${encodeURIComponent(name)}`,
      {
        method: 'PUT',
        body: JSON.stringify(patch),
      },
    ),

  assistantChat: (prompt: string, selectedTicketId?: string | null) =>
    requestJson<{ message: string | null; state: WorkspaceState }>('/api/assistant/chat', {
      method: 'POST',
      body: JSON.stringify({ prompt, selected_ticket_id: selectedTicketId }),
    }),

  assistantApply: () =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/assistant/apply', {
      method: 'POST',
    }),

  assistantDiscard: () =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/assistant/discard', {
      method: 'POST',
    }),

  assistantClear: () =>
    requestJson<{ message: string; state: WorkspaceState }>('/api/assistant/clear', {
      method: 'POST',
    }),
};
