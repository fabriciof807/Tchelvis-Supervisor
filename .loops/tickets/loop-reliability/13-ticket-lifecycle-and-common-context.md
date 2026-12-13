---
id: "13"
title: "Guarda monotônica de status de ticket e _common.md de primeira classe"
status: merged
blocked_by: ["12"]
files: ["src/orch/store.rs", "src/tickets/markdown.rs", "src/tickets/mod.rs", "src/loops/cli.rs", "src/loops/engine.rs", "src/loops/adapters.rs"]
workflow: worker-reviewer
gate_cmds: ["cargo test --lib orch::store", "cargo test --lib tickets", "cargo test --lib loops::cli"]
domain: []
run_id: 20261211-202358-a7dd
---
## Goal
Impedir que a finalização de um loop regrida um ticket já `merged`/`done`/`cancelled` para `needs_decision`/`failed`, e tornar `_common.md` / `kind: context` contexto compartilhado de primeira classe (ignorado sem warning no `ticket sync` e injetado automaticamente nas runs da feature).

## From the spec
Fonte: `docs/superpowers/specs/2026-12-11-loop-reliability-campaigns-design.md` (§ Onda 4 — 4.2).
- Guarda monotônica de status:
  - `record_ticket_loop_final` em `src/orch/store.rs` só atualiza `status` quando o status atual do ticket for não-terminal (`backlog`, `ready`, `running`, `needs_decision`, `failed`).
  - Nunca sobrescreve `merged`, `done` ou `cancelled` (nem em `orch.db`, nem reescrevendo frontmatter em `record_ticket_final` de `src/loops/cli.rs`).
- Contexto compartilhado (`_common.md` / `kind: context`):
  - `sync_repo_tickets` em `src/tickets/markdown.rs` ignora arquivos cujo nome comece com `_` (como `_common.md`) ou cujo frontmatter declare `kind: context`, sem emitir warnings de parse.
  - Ao iniciar uma run vinculada a um ticket (`tchelvis loop run --ticket <id>`), se existir `<feature>/_common.md` (ou arquivos `kind: context` no mesmo diretório da feature), o conteúdo é lido (sem seguir symlinks, respeitando limite de tamanho) e injetado automaticamente no contexto de entrada de todas as etapas da run (ex.: `.tchelvis-loop/in/campaign-context.md` + referência automática no prompt).

## Start here
- `src/orch/store.rs` — `record_ticket_loop_final`.
- `src/tickets/markdown.rs` — `sync_repo_tickets`, `ParsedTicketFrontmatter`.
- `src/tickets/mod.rs` — `TicketStatus::is_terminal`.
- `src/loops/cli.rs` — `record_ticket_final` e montagem de `input_prompt` / arquivos de entrada em `loop run --ticket`.

## Out of scope
- Limpeza automática de workspace no merge (ticket `14`).
- `loop watch` e contadores de trabalho refeito (ticket `15`).

## Acceptance criteria
- [ ] Chamar `record_ticket_loop_final` (e `record_ticket_final`) após o ticket já estar em `merged`, `done` ou `cancelled` preserva o status terminal intacto em `orch.db` e no frontmatter `.md` — provado por testes em `orch::store` e `loops::cli`.
- [ ] `tchelvis ticket sync` em pasta contendo `_common.md` e um arquivo `notes.md` com `kind: context` conclui com `0` warnings e sem criar tickets espúrios — provado por teste em `tickets::markdown`.
- [ ] `loop run --ticket` numa feature que possui `_common.md` disponibiliza seu conteúdo automaticamente para todas as etapas da run — provado por teste em `loops::cli`.

## Verification
`cargo test --lib orch::store && cargo test --lib tickets && cargo test --lib loops::cli`
