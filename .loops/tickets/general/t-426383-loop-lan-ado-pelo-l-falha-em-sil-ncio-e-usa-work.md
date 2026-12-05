---
id: t-426383
title: Loop lançado pelo [l] falha em silêncio e usa workflow padrão inexistente
status: backlog
blocked_by: []
files: [src/tui/board.rs]
workflow: planner-worker-reviewer
gate_cmds: [cargo test]
run_id:
---
## Goal
`[l]` no board lança um loop com um padrão que existe e informa o usuário quando o lançamento falha.

## Problem
`launch_selected_loop` (`src/tui/board.rs`) usa `"implement-gate-review"` como padrão quando o ticket não tem `workflow`. Esse workflow não existe (só `planner-worker-reviewer`, `worker-reviewer` e `worker`). Além disso o processo é disparado com stdin/stdout/stderr em `/dev/null` e só se checa se o `spawn` funcionou: o TUI mostra "Loop ... launched" mesmo quando `tchelvis loop run` sai com erro logo em seguida (workflow inexistente, ticket inexistente, repo inválido).

## What needs to be done (a detalhar na spec)
- Trocar o padrão por um workflow existente (ou resolver o padrão a partir dos workflows disponíveis) em vez de uma string fixa.
- Validar o workflow antes de lançar e mostrar erro claro no `status_message` se não existir.
- Detectar falha imediata do `loop run` (por exemplo capturar a saída de erro e o código de saída de um lançamento curto) e mostrá-la, sem bloquear o TUI.
- Decidir na spec: padrão configurável em `config.toml`?; como relacionar com a futura renomeação do campo `workflow:` para `loop:` (ROADMAP).

## Acceptance (a refinar na spec)
- Ticket sem `workflow` lança um loop existente ou mostra erro explícito.
- Falha ao iniciar o loop aparece na barra de status.
- Testes determinísticos, sem rede.

## Status
Só ticket: implementação não autorizada ainda.
