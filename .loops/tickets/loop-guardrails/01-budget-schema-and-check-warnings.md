---
id: "01"
title: "Schema TOML de budgets (max_turns/max_tokens/max_cost_usd) e aviso em check"
status: ready
blocked_by: []
files: ["src/loops/workflow.rs", "src/loops/models.rs", "src/loops/preflight.rs", "src/loops/agy_notice.rs", "src/loops/adapters.rs", "src/loops/cli.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::workflow", "cargo test --lib loops::models", "cargo test --lib loops::preflight"]
run_id:
---

## Goal
Adicionar `max_turns`, `max_tokens` e `max_cost_usd` ao schema de `Workflow`/`Stage`, reservar `"cycle.diff"` na validação e emitir aviso em `preflight`/`check` quando `max_cost_usd` incidir sobre `Provider::Agy`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md#52-schema-toml-de-budgets-reserva-de-cyclediff-e-aviso-em-loop-check`
- `Workflow`, `Stage`, `UnresolvedWorkflow` e `UnresolvedStage` ganham `max_turns: Option<u64>`, `max_tokens: Option<u64>`, `max_cost_usd: Option<f64>` com `#[serde(default, skip_serializing_if = "Option::is_none")]`, registrados em `WORKFLOW_KEYS` e `STAGE_KEYS`.
- Rejeitar `max_turns = 0`, `max_tokens = 0`, `max_cost_usd <= 0` / não finito, e qualquer `max_*` em etapas `command`.
- `"cycle.diff"` é reservado como leitura opt-in: proibido em `writes`, aceito em `reads` sem produtor prévio e proibido quando `diff_only == true`.
- `models::resolve_workflow` preserva os campos de budget nos dois ramos; `preflight.rs` expõe helper de aviso quando `max_cost_usd` cobre etapa com `Provider::Agy`.

## Start Here
- `src/loops/workflow.rs` — `WORKFLOW_KEYS`, `STAGE_KEYS`, `Workflow`, `Stage`, `RESERVED_READ_AND_WRITE`.
- `src/loops/models.rs` — `resolve_workflow`.
- `src/loops/preflight.rs` — `probe_targets_split` e diagnósticos de check.

## Invariants (Must Not Break)
- TOMLs existentes sem `max_*` continuam válidos e idênticos na serialização.
- Todos os literais de `Workflow { ... }` e `Stage { ... }` em testes unitários compilam.

## Out of Scope
- Enforcement em runtime (`engine.rs`, `interactive.rs`) e flags de `loop run` (ticket `05`).

## Acceptance Criteria
- [ ] `parse_workflow` aceita `max_turns`/`max_tokens`/`max_cost_usd` válidos, rejeita zeros/negativos/`NaN`/em `command`, e rejeita `cycle.diff` em `writes` ou `diff_only = true` — provado por testes unitários em `loops::workflow`.
- [ ] `resolve_workflow` preserva budgets de workflow e stage — provado por teste unitário em `loops::models`.
- [ ] Helper de `preflight` retorna aviso quando `max_cost_usd` incide sobre `Provider::Agy` — provado por teste unitário em `loops::preflight`.

## Verification Gate
- Required: `cargo test --lib loops::workflow && cargo test --lib loops::models && cargo test --lib loops::preflight`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
