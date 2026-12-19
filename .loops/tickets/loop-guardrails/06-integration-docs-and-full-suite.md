---
id: "06"
title: "Integração E2E, docs (README/ROADMAP/DECISIONS) e suíte completa"
status: ready
kind: integration
blocked_by: ["05"]
files: ["src/loops/**/*.rs", "tests/**/*.rs", "README.md", "ROADMAP.md", "CHANGELOG.md", "docs/DECISIONS.md"]
loop: worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---

## Goal
Validar ponta a ponta `NO_PROGRESS`, `cycle.diff` e budgets (incluindo `loop resume` e `campaign` com `FailureKind`), atualizar a documentação e garantir a suíte completa verde.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md` (§5 e §8)
- Adicionar testes de integração cobrindo `NO_PROGRESS` (inclusive pós-`resume`), `BudgetExceeded` e `cycle.diff`.
- Documentar `max_turns`, `max_tokens`, `max_cost_usd`, `NO_PROGRESS`, `BUDGET_EXCEEDED` e `cycle.diff` em `README.md`, `CHANGELOG.md` (`[Unreleased]`), `ROADMAP.md` (marcar como entregue) e `docs/DECISIONS.md`.
- Garantir `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` e `cargo test` passando integralmente.

## Start Here
- `tests/` — suítes existentes de integração de loops (`loop_integration*`).
- `README.md`, `ROADMAP.md`, `CHANGELOG.md`, `docs/DECISIONS.md`.

## Invariants (Must Not Break)
- Nenhuma quebra em `campaign_e2e`, `caches_retention_e2e` ou compatibilidade de `state.json` v1.

## Out of Scope
- `Provider::Codex`, `incus` ou funcionalidades fora da spec `2026-12-19-loop-guardrails-design.md`.

## Acceptance Criteria
- [ ] Testes de integração ponta a ponta para `NO_PROGRESS`, `BudgetExceeded` e `cycle.diff` passam — provado por `cargo test`.
- [ ] Documentação atualizada e consistente com a CLI/schema implementados — provado por revisão e `cargo test`.
- [ ] `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` passa sem erros ou warnings — provado pelo Verification Gate.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
