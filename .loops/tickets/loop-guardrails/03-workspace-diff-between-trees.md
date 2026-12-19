---
id: "03"
title: "Workspace::diff_between_trees com filtro de ruído para cycle.diff"
status: ready
blocked_by: []
files: ["src/loops/workspace.rs"]
loop: worker-reviewer
gate_cmds: ["cargo test --lib loops::workspace"]
run_id:
---

## Goal
Adicionar `Workspace::diff_between_trees(from_tree, to_tree)` com filtro de arquivos ruidosos (`is_noisy_diff_path`) e limite `MAX_DIFF_BYTES` para suportar `cycle.diff`.

## Spec Contract
- Source: `docs/superpowers/specs/2026-12-19-loop-guardrails-design.md#53-workspacediff_between_trees`
- Trait `Workspace` recebe `fn diff_between_trees(&self, from_tree: &str, to_tree: &str) -> Result<String>` com implementação default delegando para `self.diff(to_tree)`.
- `GitWorkspace::diff_between_trees`: retorna `Ok(String::new())` se `from_tree == to_tree`; caso contrário, executa `run_bounded_git_diff` entre `from_tree` e `to_tree` aplicando `is_noisy_diff_path` e limite `MAX_DIFF_BYTES` (`2 MiB`).

## Start Here
- `src/loops/workspace.rs` — trait `Workspace`, `GitWorkspace::diff` e `run_bounded_git_diff`.

## Invariants (Must Not Break)
- Fakes de `Workspace` em outros módulos continuam compilando sem alterações graças à implementação default.
- Git continua rodando isolado (`--no-ext-diff --no-textconv`) com `is_noisy_diff_path`.

## Out of Scope
- Injeção de `cycle.diff` em `.tchelvis-loop/in/` (ticket `04`).

## Acceptance Criteria
- [ ] `diff_between_trees(a, a)` retorna string vazia — provado por teste unitário em `loops::workspace`.
- [ ] `diff_between_trees(a, b)` retorna apenas o diff incremental `a..b` excluindo caminhos ruidosos (`Cargo.lock`, etc.) — provado por teste unitário em `loops::workspace`.

## Verification Gate
- Required: `cargo test --lib loops::workspace`
- Unavailable: None

## Escalation Rule
- Stop and set `status: needs_decision` if any contract in `Spec Contract` conflicts with disk state or requires an unapproved design trade-off.

## Handoff
- State / blocker / worktree:
