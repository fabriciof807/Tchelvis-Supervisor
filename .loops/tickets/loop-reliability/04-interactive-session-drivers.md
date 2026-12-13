---
id: "04"
title: "Interface InteractiveSession e drivers estruturados (stream-json, rpc, acp)"
status: merged
blocked_by: ["02"]
files: ["src/loops/interactive.rs", "src/loops/adapters.rs", "src/loops/mod.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo test --lib loops::interactive", "cargo test --lib loops::adapters"]
domain: []
run_id: 20261211-152150-8a63
---
## Goal
Implementar a abstração `InteractiveSession` e os drivers de protocolo estruturado bidirecional sobre stdio para os 4 providers (`claude`/`agy` via `stream-json`, `pi` via `rpc`, `opencode` via `acp`), preservando 100% da telemetria de uso e ferramentas abertas.

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 1 — 1.3 Dois modos de execução).
- Nova interface `InteractiveSession` (`send_message`, `next_event`, `cancel`) em `src/loops/interactive.rs`, sem alocar PTY.
- Drivers estruturados para os 4 providers:
  - `claude` e `agy`: `--input-format stream-json --output-format stream-json` (NDJSON bidirecional em `stdin`/`stdout`).
  - `pi`: `--mode rpc` (JSON-RPC bidirecional em `stdin`/`stdout` com suporte a comando `steer`/mensagem mid-turn).
  - `opencode`: `opencode acp` (Agent Client Protocol — JSON-RPC bidirecional sobre stdio, inicialização de sessão, `session/prompt`, `session/cancel`).
- Cada driver produz eventos estruturados compatíveis com `StreamState` (`usage`: turns/tokens/cache/custo, `ToolView` para `running_tools`, `last_event`, erro/conclusão de turno) e aceita envio de aviso estruturado (ex.: aviso de tempo restante).
- Helper de validação de suporte (`check_interactive_support`) para checar se o CLI instalado expõe a flag/subcomando esperado (usado por `loop check` no ticket `05`).

## Start here
- `src/loops/adapters.rs` — `command(...)`, `StreamState`, `ToolView`, parsers JSON existentes de `claude`, `agy`, `pi` e `opencode`.
- `src/loops/mod.rs` — registrar `pub mod interactive;`.

## Out of scope
- Ligar `--interactive` no `Engine`, `sandbox.rs` ou `cli.rs` (ticket `05`).
- Qualquer implementação de PTY (fora de escopo na spec).

## Acceptance criteria
- [ ] `InteractiveSession` gera argv correto e serializa/deserializa frames bidirecionais para `claude` (`stream-json`), `agy` (`stream-json`), `pi` (`rpc`) e `opencode` (`acp`) — provado por testes unitários em `loops::interactive`.
- [ ] Cada um dos 4 drivers processa um stream simulado com início/fim de ferramenta e métricas finais, populando `ToolView::Open`/`NoneOpen` e `Usage` (tokens, cache, custo) sem perda — provado por testes unitários em `loops::interactive`.
- [ ] `send_message` formata corretamente o frame de aviso de tempo restante em cada um dos 3 protocolos (`stream-json`, `rpc`, `acp`) e `cancel` emite encerramento limpo — provado por testes unitários em `loops::interactive`.

## Verification
`cargo test --lib loops::interactive && cargo test --lib loops::adapters`
