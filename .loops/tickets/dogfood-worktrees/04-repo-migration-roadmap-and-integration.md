---
id: "04"
title: "Migrar .loops/loops/, limpar tickets/ROADMAP e integrar"
status: ready
kind: integration
blocked_by: ["01", "02", "03"]
files: [".loops/workflows/**", ".loops/loops/**", ".loops/tickets/general/**", "ROADMAP.md", "CHANGELOG.md", "docs/DECISIONS.md", "src/loops/**/*.rs", "src/tickets/**/*.rs", "src/tui/**/*.rs"]
loop: worker-reviewer
gate_cmds: ["cargo fmt --check", "cargo clippy --all-targets -- -D warnings", "cargo test"]
run_id:
---

## Goal
Aplicar a migração do layout `.loops/` deste repositório, atualizar tickets legados e `ROADMAP.md`, e validar a integração completa dos tickets `01`–`03`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-dogfood-worktrees-design.md#54-migração-de-loops-do-repo-limpeza-de-tickets-e-atualização-do-roadmapmd`
- Migrar `.loops/workflows/{fast-worker-reviewer,planner-worker-reviewer,worker-reviewer,worker}.toml` para `.loops/loops/*.toml` via `scripts/migrate-loops-layout.sh`.
- Marcar `status: done` nos tickets já entregues em `.loops/tickets/general/`: `t-122161`, `t-165358`, `t-171361`, `t-273224`, `t-426383`, `t-67239`, `t-925912` (preservar `t-250541` em `backlog` e `t-500379` em `cancelled`).
- Atualizar `ROADMAP.md`, `CHANGELOG.md` (`[Unreleased]`) e `docs/DECISIONS.md` refletindo `v0.5.0`, itens congelados (`report.html`, `startup_stall_secs`, M15 compactação/multi-cliente, M16 `tmux` nativo) e próximos marcos (`loop-guardrails`, `codex` opcional, `M5b` sob demanda).

## Start Here
- `scripts/migrate-loops-layout.sh` e `docs/migrations/2026-12-loops-layout.md`.
- `ROADMAP.md`, `CHANGELOG.md`, `docs/DECISIONS.md`.
- `.loops/tickets/general/*.md`.

## Invariants (Must Not Break)
- Não remover `.loops/tickets/general/t-250541` (`backlog` adiado) nem `t-500379` (`cancelled`).
- Não alterar comportamento de `src/` além de correções de integração entre `01`–`03`.

## Out of Scope
- Implementar `loop-guardrails` (`NO_PROGRESS`, budgets, `cycle.diff`) ou `Provider::Codex`.

## Acceptance Criteria
- [ ] `tchelvis loop list` e `tchelvis workflow list` rodam no repo sem aviso `old .loops layout detected` — provado por execução CLI local.
- [ ] `tchelvis ticket lint` passa sem erros e `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` passa integralmente — provado pelo Verification Gate.

## Verification Gate
- Required: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
