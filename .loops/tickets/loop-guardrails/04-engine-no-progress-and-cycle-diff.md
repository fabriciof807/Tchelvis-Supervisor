---
id: "04"
title: "Curto-circuito NO_PROGRESS (rejected_trees + resume) e cycle.diff no Engine"
status: ready
blocked_by: ["01", "02", "03"]
files: ["src/loops/engine.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::engine"]
run_id:
---

## Goal
Implementar detecção de estagnação `NO_PROGRESS` pós-worker (sem alteração após `RETRY` ou retorno a árvore em `rejected_trees`, persistido no `resume`) e gerar `cycle.diff` quando declarado em `stage.reads`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md#54-curto-circuito-no_progress-e-artefato-cyclediff`
- `Engine` e `FrozenRunConfig` (`#[serde(default)]`) mantêm `rejected_trees: BTreeSet<String>` (preenchido quando `gate` falha em definitivo pós-`autofix` ou `verdict_gate` retorna `RETRY`) e `cycle_start_tree` (atualizado a cada `current_cycle + 1`).
- Em etapa `edits == true`: se `had_prior_retry && post_tree == pre_tree`, ou se `rejected_trees.contains(&post_tree)`, grava `exec.outcome = "NO_PROGRESS"` e finaliza com `RunStatus::Escalate`, `FailureKind::NoProgress`.
- Antes de etapa com `diff_only == false` e `"cycle.diff"` em `stage.reads`, gera `cycle.diff` via `diff_between_trees(cycle_start_tree, active_tree)` e entrega em `.tchelvis-loop/in/cycle.diff` via `prepare_exchange`.

## Start Here
- `src/loops/engine.rs` — `FrozenRunConfig`, `Engine::with_resume`, loop principal de execução de stages e `prepare_exchange`.

## Invariants (Must Not Break)
- `diff_only = true` continua recebendo `current.diff` (`-U8`), nunca `cycle.diff`.
- `repeated_root_cause` do `gate` e `autofix` continuam funcionando sem regressões.

## Out of Scope
- Enforcement de `max_turns`/`max_tokens`/`max_cost_usd` e flags CLI (ticket `05`).

## Acceptance Criteria
- [ ] Worker (`edits = true`) que sai de `RETRY` ou `gate` falho com `post_tree == pre_tree` encerra com `Escalate` + `FailureKind::NoProgress` — provado por teste em `loops::engine`.
- [ ] Oscilação `A -> B -> A` (inclusive após `Engine::with_resume`) dispara `NO_PROGRESS` na volta para `A` — provado por teste em `loops::engine`.
- [ ] Etapa com tools lendo `"cycle.diff"` recebe apenas as mudanças do ciclo atual — provado por teste em `loops::engine`.

## Verification Gate
- Required: `cargo test --lib loops::engine`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
