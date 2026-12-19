---
id: "05"
title: "Enforcement de budgets (one-shot, mid-turn --interactive e flags CLI)"
status: ready
blocked_by: ["04"]
files: ["src/loops/engine.rs", "src/loops/interactive.rs", "src/loops/cli.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::interactive", "cargo test --lib loops::engine", "cargo test --lib loops::cli"]
run_id:
---

## Goal
Aplicar `max_turns`, `max_tokens` e `max_cost_usd` no `Engine` (pré-stage, mid-turn em `--interactive` e pós-stage em one-shot), expor overrides via CLI em `loop run` e exibir avisos de `max_cost_usd` em `loop check`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md#55-enforcement-de-budgets-em-one-shot---interactive-e-cli`
- Consumo: `turns = usage.turns.unwrap_or(0)`, `tokens = input_tokens + output_tokens` (sem `cache_read_tokens` bruto), `cost_usd` avaliado quando `Some(c)`.
- `src/loops/interactive.rs`: `InteractiveSession` recebe `StageBudgetLimits` (`min(stage.max_*, saldo_restante_workflow)`); ao exceder em qualquer evento de `Usage`, fecha stdin, drena/reap do filho e retorna corte por budget.
- `src/loops/engine.rs`: corta no pré-stage (`>= workflow.max_*`), no corte mid-turn de `interactive` (fazendo `snapshot()` antes de encerrar) e no pós-stage (`> limit`), gravando `exec.outcome = "BUDGET_EXCEEDED"` + `RunStatus::Escalate` + `FailureKind::BudgetExceeded`.
- `src/loops/cli.rs`: flags `--max-turns`, `--max-tokens`, `--max-cost-usd` em `loop run` (propagadas em `FrozenRunConfig`), uso de `FailureKind::from_db_str`, e exibição de avisos de `max_cost_usd` em `cmd_check`.

## Start Here
- `src/loops/interactive.rs` — `InteractiveSession` e leitura de stream JSON.
- `src/loops/engine.rs` — `run_interactive_stage` e consolidação pós-etapa.
- `src/loops/cli.rs` — `LoopCommands::Run`, `cmd_check`, `failure_kind_from_db`.

## Invariants (Must Not Break)
- `--interactive` cancelado por budget sempre fecha stdin e faz reap do child process sem vazamento.
- Runs sem `max_*` configurados mantêm comportamento e saída 100% inalterados.

## Out of Scope
- Testes E2E de integração cruzada e documentação em `README.md`/`ROADMAP.md` (ticket `06`).

## Acceptance Criteria
- [ ] `--interactive` interrompe mid-turn ao ultrapassar `max_turns`, `max_tokens` ou `max_cost_usd` e finaliza com `Escalate` + `BudgetExceeded` — provado por testes em `loops::interactive` e `loops::engine`.
- [ ] Pré-stage e pós-stage one-shot cortam quando budget de workflow ou stage é excedido — provado por testes em `loops::engine`.
- [ ] `tchelvis loop run --max-turns --max-tokens --max-cost-usd` sobrescreve o workflow e `loop check` imprime aviso para `Provider::Agy` com `max_cost_usd` — provado por testes em `loops::cli`.

## Verification Gate
- Required: `cargo test --lib loops::interactive && cargo test --lib loops::engine && cargo test --lib loops::cli`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
