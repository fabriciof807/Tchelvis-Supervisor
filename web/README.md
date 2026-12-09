# Tchelvis Web UI (`web/`)

Interface web standalone (React 19 + TypeScript + Tailwind CSS v4 + Vite) feita para substituir/complementar a TUI do Tchelvis atrás de um servidor HTTP Rust (ex.: `tchelvis web` com `axum`).

## Como rodar e compilar

```bash
cd web
npm install
npm run build      # gera assets estáticos em web/dist/
```

Em desenvolvimento (com o backend Rust rodando em `http://127.0.0.1:3000`):

```bash
npm run dev        # sobe Vite em :5173 fazendo proxy de /api/* para :3000
```

Você pode alterar o destino do proxy via `VITE_API_TARGET=http://127.0.0.1:8080 npm run dev`.

## Contrato REST esperado do Backend Rust (`/api/*`)

A fonte da verdade para todos os tipos JSON e rotas está em:
- `src/types.ts` (`WorkspaceState`, `TicketRecord`, `LoopRunRecord`, `LoopDef`, `WorkflowDef`, `RoleDef`, `GateTemplateDef`, `AssistantMessage`, `AssistantAction`)
- `src/api.ts` (todas as chamadas HTTP do cliente)

### Endpoints

| Método | Rota | Propósito |
| :--- | :--- | :--- |
| `GET` | `/api/state` | Retorna o `WorkspaceState` completo (tickets, runs, loops, workflows, roles, gates, assistant). |
| `POST` | `/api/tickets/sync` | Recarrega `.loops/tickets/` do disco e retorna `{ message, state }`. |
| `POST` | `/api/tickets` | Cria ticket (`title`, `feature`, `workflow`, `blocked_by`, `briefing_md`, `is_general`). |
| `PATCH` | `/api/tickets/*id` | Atualiza parcialmente um ticket (`status`, `title`, `blocked_by`, `workflow`, `briefing_md`, etc.). Note que `id` pode conter `/` (ex.: `ux/01-primitivas`). |
| `DELETE` | `/api/tickets/*id` | Remove ticket. |
| `POST` | `/api/loops/run` | Lança um loop para um ticket (`ticket_id`) ou avulso (`loop_name`, `prompt`). |
| `POST` | `/api/runs/:runId/stop` | Interrompe um run em andamento. |
| `POST` | `/api/loops` | Cria novo loop (`name`, `description`). |
| `PUT` | `/api/loops/:name` | Atualiza loop (`max_cycles`, `stages`, etc.) e persiste TOML + validação. |
| `POST` | `/api/workflows` | Cria novo workflow (`name`, `description`). |
| `PUT` | `/api/workflows/:name` | Atualiza workflow (`steps`, etc.) e persiste TOML. |
| `POST` | `/api/workflows/:name/run` | Inicia execução sequencial do workflow. |
| `POST` | `/api/workflows/:name/control` | Controla workflow em execução/pausado (`action`: `stop` \| `resume` \| `skip` \| `abort`, `prompt?`). |
| `PUT` | `/api/blocks/roles/:name` | Salva conteúdo Markdown de um role prompt (`content`). |
| `PUT` | `/api/blocks/gates/:name` | Atualiza template de command gate (`description`, `checks`, `gate_mode`, `writes`). |
| `POST` | `/api/assistant/chat` | Envia prompt ao assistant (`prompt`, `selected_ticket_id?`). |
| `POST` | `/api/assistant/apply` | Aplica `pending_actions` confirmadas em `orch.db`. |
| `POST` | `/api/assistant/discard` | Descarta `pending_actions`. |
| `POST` | `/api/assistant/clear` | Limpa histórico da sessão do assistant. |

### Servindo a UI pelo binário Rust

1. Sirva `web/dist/` como arquivos estáticos (via `tower-http::services::ServeDir` ou embarcado com `rust-embed`).
2. Faça fallback de rotas não-`/api/*` para `web/dist/index.html` (SPA).
3. Todas as mutações devolvem `{ message, state }` com o `WorkspaceState` atualizado (ou `{ error }` com status 4xx/5xx em caso de erro).
