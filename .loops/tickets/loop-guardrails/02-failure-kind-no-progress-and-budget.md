---
id: "02"
title: "FailureKind::{NoProgress, BudgetExceeded} em state, routing, stats e report"
status: ready
blocked_by: []
files: ["src/loops/state.rs", "src/loops/routing.rs", "src/loops/report.rs", "src/loops/usage_report.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::state", "cargo test --lib loops::routing", "cargo test --lib loops::report", "cargo test --lib loops::usage_report"]
run_id:
---

## Goal
Adicionar `FailureKind::NoProgress` (`"no_progress"`) e `FailureKind::BudgetExceeded` (`"budget_exceeded"`) em `state.rs` e garantir tratamento correto em `routing.rs`, `report.rs` e `usage_report.rs`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md#51-failurekindnoprogress-budgetexceeded`
- `FailureKind` ganha `NoProgress` (`as_str() => "no_progress"`) e `BudgetExceeded` (`as_str() => "budget_exceeded"`), mais `pub fn from_db_str(raw: &str) -> Option<Self>`.
- `routing::failure_kind_for_execution` mapeia `"NO_PROGRESS" => Some(FailureKind::NoProgress)` e `"BUDGET_EXCEEDED" => Some(FailureKind::BudgetExceeded)` (usando `FailureKind::from_db_str`).
- `routing::consecutive_non_infra_failures`: `FailureKind::BudgetExceeded` (e legado `outcome == "BUDGET_EXCEEDED"`) executa `continue` sem acionar `auto_demote`; `FailureKind::NoProgress` conta normalmente.
- `report.rs` e `usage_report.rs` exibem e agregam ambos os valores em `--by failure_kind` e `--failure-kind`.

## Start Here
- `src/loops/state.rs` — `FailureKind`.
- `src/loops/routing.rs` — `failure_kind_for_execution`, `consecutive_non_infra_failures`.
- `src/loops/report.rs` e `src/loops/usage_report.rs`.

## Invariants (Must Not Break)
- `LOOP_STATE_SCHEMA_VERSION` permanece `1` e `state.json` existentes continuam carregando.

## Out of Scope
- Lógica de disparo de `NO_PROGRESS` ou budgets em `engine.rs` / `cli.rs` (tickets `04` e `05`).

## Acceptance Criteria
- [ ] `FailureKind::{NoProgress, BudgetExceeded}` serializam/deserializam e passam por `from_db_str` — provado por testes unitários em `loops::state`.
- [ ] `auto_demote` conta `NoProgress` e ignora `BudgetExceeded` sem quebrar a sequência — provado por testes unitários em `loops::routing`.
- [ ] `report` e `loop stats` agrupam e renderizam `no_progress` e `budget_exceeded` — provado por testes em `loops::report` e `loops::usage_report`.

## Verification Gate
- Required: `cargo test --lib loops::state && cargo test --lib loops::routing && cargo test --lib loops::report && cargo test --lib loops::usage_report`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
