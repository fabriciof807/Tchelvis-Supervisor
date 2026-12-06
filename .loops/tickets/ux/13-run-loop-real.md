---
id: "13"
title: Loops - [Run Loop] dispara execução real
status: merged
blocked_by: ["12"]
files: ["src/tui/launch.rs", "src/tui/workflows.rs", "src/tui/mod.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-224625-3308
---
## Goal
`R`/`[Run Loop]` abre um modal com prompt ou input file e lança o loop de verdade; o run aparece em General.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#2-loops-decisão-8-forma-a` (`[Run Loop]`)
- Novo `src/tui/launch.rs`: fronteira injetável (`trait Spawner`) que monta e dispara `tchelvis <args>` com o mesmo mecanismo do `[l]` do Board (`--detach` se `HC_TERMINAL_ID`; senão segundo plano com stdio nulo). Teste usa spawner fake.
- Modal: prompt multilinha (`text_input.rs`) ou caminho de input file → `loop run <nome> <prompt>` / `--input-file <path>`.
- Bloqueado com erro de validação (`Execution blocked: <erro>`) ou dirty (`save first`). Remove o stub "validated and ready".
- `mod.rs`: só registrar o módulo.

## Start Here
- `src/tui/workflows.rs` — `trigger_run`
- `src/tui/board.rs` — `launch_selected_loop` (referência do mecanismo; não alterar)

## Invariants (Must Not Break)
- `[l]` do Board.

## Out of Scope
- Workflows (20).

## Acceptance Criteria
- [ ] Spawner fake recebe `["loop","run",<nome>,<prompt>]` e, com arquivo, `--input-file` — teste.
- [ ] Bloqueado com erro de validação e com dirty — teste.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
