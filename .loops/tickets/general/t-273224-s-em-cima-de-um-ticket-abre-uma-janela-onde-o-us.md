---
id: t-273224
title: s abre um seletor de status do ticket
status: backlog
blocked_by: []
files: ["src/tui/board.rs", "README.md", "CHANGELOG.md", "docs/DECISIONS.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
No board do TUI, `s` sobre um ticket abre uma janela (modal) em que o usuário escolhe explicitamente o novo status.

## Problem
`s` chama `cycle_selected_ticket_status` (`src/tui/board.rs`), que gira o status às cegas (Backlog→Ready→Running→NeedsDecision→Done→Backlog) sem confirmação. Um toque errado muda o estado, pode marcar como `done` ou `running` algo que não foi feito/lançado, e para voltar é preciso girar o ciclo inteiro.

## What needs to be done
- `s` abre um modal listando os destinos manuais: backlog, ready, blocked, needs_decision, done, cancelled (lista final a fechar na spec).
- `running` e `merged` não são escolhas manuais: pertencem ao loop.
- Navegar com ↑/↓ (ou j/k), Enter confirma, Esc cancela sem alterar nada.
- O status atual vem destacado; escolher o mesmo status não faz nada.
- A mudança reaproveita `update_ticket` e a sincronização do frontmatter já existente.
- O ciclo antigo é removido.

## Acceptance
- Esc nunca altera o ticket.
- Cada destino listado grava o status no `orch.db` e no frontmatter.
- Testes cobrem abrir, escolher, cancelar e destinos proibidos.

## Decisões (usuário, 2026-12-05)
- `failed` fora dos destinos manuais; "blocked" é rótulo de `needs_decision` (sem status novo).

## Spec
docs/superpowers/specs/2026-12-05-ticket-status-selector-design.md
