---
id: t-165358
title: cabeçalho do ticket usa melhor o espaço do painel
status: backlog
blocked_by: [t-273224]
files: ["src/tui/board.rs", "CHANGELOG.md", "docs/DECISIONS.md"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---
## Goal
O cabeçalho do ticket no painel de detalhe (direita) fica enxuto: título na primeira linha, workflow na segunda, sem a linha de status.

## Decision (usuário, 2026-12-05)
- É o painel de detalhe da direita, não a lista da esquerda.
- O `Status` sai do cabeçalho: a lista já agrupa os tickets por status.
- Resultado esperado:
```
testes/01 Verificar se os loops estão funcionando
implement-gate-review
```

## Problem
Hoje o cabeçalho tem duas linhas com informação redundante:
```
testes/01 Verificar se os loops estão funcionando
Status: ready  Workflow: implement-gate-review
```
O status repete o que a lista já mostra e o rótulo `Workflow:` ocupa espaço sem acrescentar nada (`src/tui/board.rs`, render do detalhe do ticket).

## What needs to be done
- Remover `Status:` do cabeçalho do ticket.
- Linha 2 mostra só o workflow (`(default)` se não houver), em cor discreta.
- Respeitar a largura do painel: título longo quebra ou trunca com `…` sem estourar; workflow idem.
- O espaço liberado fica para o conteúdo do ticket (dependências, arquivos, gates, descrição).
- Run avulso e outros itens do detalhe não mudam.

## Acceptance
- Cabeçalho tem no máximo 2 linhas em painel largo e não estoura em painel estreito.
- Testes de renderização em pelo menos duas larguras.

## Spec
docs/superpowers/specs/2026-12-05-ticket-header-space-design.md
