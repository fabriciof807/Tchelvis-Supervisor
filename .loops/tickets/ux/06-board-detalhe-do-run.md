---
id: "06"
title: Board - detalhe do run com Stage Executions e relatório
status: merged
blocked_by: ["05"]
files: ["src/tui/board.rs"]
workflow: planner-worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id: 20261205-200232-0e94
---
## Goal
Selecionar um run mostra cabeçalho, caixa de progresso, um card por execução de estágio e o relatório do loop.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-05-tui-ux-mockup-adaptation-design.md#detalhe-de-run-item-de-runs-without-ticket`
- Cabeçalho: `⟳ run-id (loop)` + 1ª linha do `input.md` do run em muted.
- Mesma caixa de progresso do ticket 04 (reutilizar a função).
- `STAGE EXECUTIONS`: card por `RunState.executions`: linha 1 `[stage] cycle n` + à direita `VERDICT (3.1s)` (veredito ou `outcome`, `duration_ms`); linha 2 `error` ou resumo disponível, truncado.
- Relatório: se existir `report.md` no run dir, `Loop Report: <run-id>` + Markdown; senão chips `Loop`, `Status (cycle X/Y)`, `Branch`.

## Start Here
- `src/tui/board.rs` — braço `BoardItem::StandaloneRun` em `render_right_pane`
- `src/loops/state.rs` — `Execution`, `RunState`

## Invariants (Must Not Break)
- Leitura de logs sob demanda (`load_run_logs_on_demand`).

## Out of Scope
- Ações do run (07).

## Acceptance Criteria
- [ ] Um card por execução com duração formatada — teste com `RunState` fake.
- [ ] Com `report.md` renderiza o relatório; sem ele, os chips — teste com tempdir.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: smoke visual em terminal real (fora do sandbox).

## Escalation Rule
- Pare e marque `status: needs_decision` (não adivinhe) se um contrato do Spec Contract conflitar com o código ou exigir trade-off não aprovado.

## Handoff
- Estado / bloqueio / worktree: (preencher só em falha ou `needs_decision`)
